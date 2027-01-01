//! `req.owner.import` and `thread import`, on the hub in memory.

use hgl_ai_owner::old;

use super::*;

/// The id of the message `n` of a thread that came with none.
fn made(thread: &str, n: u64) -> String {
    hgl_ai_owner::model::message_id(thread, n)
}

/// A thread as v2's `thread list --json` prints it: no message has an id.
pub(super) fn answered(id: &str) -> Value {
    json!({ "id": id, "kind": "question", "title": "Which rule?", "issue": "demo#12",
        "priority": "p1", "state": "answered", "seat": "w7", "context": "Two apply.",
        "created_at": "20261201T080000Z", "updated_at": "20261201T100000Z",
        "question": "Which one lowers first?", "suggested": "a", "seq": 3045,
        "options": [{ "label": "a", "line": "The first" }, { "label": "b", "line": "The other" }],
        "answer": { "choice": "accept", "option": "a", "user": "owner-a@example.org",
            "handle": "HPH", "at": "20261201T090000Z" },
        "messages": [
            { "sender": "owner", "user": "slack:T1:U1", "at": "20261201T083000Z",
              "body": "Why two?" },
            { "sender": "owner", "user": "owner-a@example.org", "handle": "HPH",
              "at": "20261201T090000Z", "body": "Answer: accept a: The first" },
            { "sender": "w7", "at": "20261201T100000Z", "body": "Done in demo#13." },
        ] })
}

fn open(id: &str) -> Value {
    let mut t = answered(id);
    let fields = t.as_object_mut().unwrap();
    fields.remove("answer");
    fields["state"] = json!("open");
    fields["updated_at"] = json!("20261201T083000Z");
    fields["messages"].as_array_mut().unwrap().truncate(1);
    t
}

fn row(id: &str, thread: &str, line: &str, at: &str) -> Value {
    json!({ "id": id, "thread": thread, "line": line, "at": at, "by": "seat-a",
        "issue": "tools#7", "link": "https://forge.example/tools/issues/7#issuecomment-1" })
}

fn text(rows: &[Value]) -> String {
    rows.iter().map(|r| format!("{r}\n")).collect()
}

impl Fleet {
    /// `hgl-ai thread import` of the file `text`: its value, and whether it succeeded.
    async fn brings(&self, text: &str, dry: bool) -> (Value, bool) {
        let hub = self.bus.connect("operator");
        let wait = Duration::hours(1);
        let dry = dry.then(|| Live::default().refresh().limits());
        let done = old::bring(&hub, old::rows(text), dry, wait).await;
        match done {
            Ok(done) => (done.value, true),
            Err(e) => {
                let with = e.downcast::<hgl_ai_kit::command::WithValue>().unwrap();
                (with.value, false)
            }
        }
    }

    /// Every document of the unit's own words, but for the kit's.
    fn written(&self) -> usize {
        let all = self.bus.writes().into_iter();
        let own = [
            "thread", "opened", "whole", "answered", "decision", "change",
        ];
        all.filter(|w| {
            own.iter()
                .any(|k| w.name.starts_with(&format!("doc.owner.{k}.")))
        })
        .count()
    }
}

/// How many are in, were there already and are refused.
fn counts(v: &Value, of: &str) -> [u64; 3] {
    ["in", "same", "refused"].map(|k| v[of][k].as_u64().unwrap())
}

#[tokio::test]
async fn an_old_thread_comes_in_once() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let file = text(&[answered(Q)]);
    let (dry, ok) = fleet.brings(&file, true).await;
    assert!(ok && counts(&dry, "threads") == [1, 0, 0] && fleet.written() == 0);
    assert_eq!(
        counts(&fleet.brings(&file, false).await.0, "threads"),
        [1, 0, 0]
    );
    let t = fleet.thread(Q).await;
    let old = answered(Q);
    for field in [
        "id",
        "kind",
        "title",
        "issue",
        "priority",
        "state",
        "seat",
        "context",
        "question",
        "options",
        "answer",
        "created_at",
        "updated_at",
    ] {
        assert_eq!(t[field], old[field], "{field}");
    }
    for n in 0..3 {
        let (new, old) = (&t["messages"][n], &old["messages"][n]);
        for field in ["sender", "user", "handle", "at", "body"] {
            assert_eq!(new[field], old[field], "{n} {field}");
        }
        assert_eq!(new["id"], json!(made(Q, n as u64)));
    }
    let via: Vec<_> = (0..3).map(|n| t["messages"][n]["via"].clone()).collect();
    assert_eq!(via, [json!("slack"), json!("page"), Value::Null]);
    assert_eq!(t["projects"], json!(["demo"]));
    let d = &t["decisions"][0];
    assert_eq!(
        (&d["line"], &d["by"], &d["at"], &d["issue"], &d["message"]),
        (
            &json!("Which rule? The first"),
            &json!("owner"),
            &json!("20261201T090000Z"),
            &json!("demo#12"),
            &json!(made(Q, 1))
        )
    );
    // It is there for the search, and nothing went out for it.
    let find = json!({ "words": "lowers", "to": "20261202T000000Z" });
    let found = fleet
        .request("console", "req.owner.find", "f-1", find)
        .await;
    assert_eq!(found.value.unwrap()["threads"][0]["id"], Q);
    assert!(fleet.sent("note.").is_empty() && fleet.sent("evt.owner.").len() == 1);

    // The same again changes nothing, also after a decision was struck here.
    let decision = d["id"].as_str().unwrap().to_owned();
    fleet.decides("s-1", strike(Q, &decision)).await;
    let before = fleet.written();
    for dry in [true, false] {
        assert_eq!(
            counts(&fleet.brings(&file, dry).await.0, "threads"),
            [0, 1, 0]
        );
    }
    assert_eq!(fleet.written(), before);
    // More words in v2, after words that were said here: both are there, and it stays struck.
    fleet.said("r-0", say(Q, "Said here.")).await;
    let mut more = answered(Q);
    let late = json!({ "sender": "w7", "at": "20261202T100000Z", "body": "Landed.",
        "outcome": true });
    more["messages"].as_array_mut().unwrap().push(late);
    let file = text(&[more]);
    assert_eq!(
        counts(&fleet.brings(&file, false).await.0, "threads"),
        [1, 0, 0]
    );
    let t = fleet.thread(Q).await;
    let said: Vec<_> = t["messages"].as_array().unwrap().iter().collect();
    let has = |body: &str| said.iter().filter(|m| m["body"] == body).count();
    assert_eq!((has("Landed."), has("Said here."), said.len()), (1, 1, 6));
    assert!(t["decisions"][0]["struck_at"].is_string() && t["decisions"][1].is_null());
    assert_eq!(
        counts(&fleet.brings(&file, false).await.0, "threads"),
        [0, 1, 0]
    );
    // Another thread under the id, and one that is not whole.
    let mut other = answered(Q);
    other["title"] = json!("Another");
    let mut cut = answered("q-00000002");
    cut["older"] = json!(3);
    let mine = fleet.said("r-1", start("Here")).await;
    let mut taken = answered(&mine);
    taken["kind"] = json!("conversation");
    let (v, ok) = fleet.brings(&text(&[other, cut, taken]), false).await;
    assert!(!ok && counts(&v, "threads") == [0, 0, 3]);
    let why: Vec<_> = (0..3)
        .map(|n| v["rows"][n]["reason"].as_str().unwrap())
        .collect();
    assert!(
        why[0].contains("is another thread now") && why[1].contains("not whole"),
        "{why:?}"
    );
    assert!(why[2].contains("another thread"), "{why:?}");
}

/// The lander refuses every landing while there is a thread whose id says another kind.
#[tokio::test]
async fn an_id_of_another_kind_is_refused_and_not_claimed() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let talk = |id: &str| {
        json!({ "id": id, "kind": "conversation", "title": "Rules", "state": "closed",
            "seat": "w7", "created_at": "20261201T080000Z",
            "updated_at": "20261201T080000Z", "seq": 1 })
    };
    let (q, c) = ("q-00000002", "c-00000003");
    let bad = text(&[talk(q), answered(c)]);
    for dry in [true, false] {
        let (v, ok) = fleet.brings(&bad, dry).await;
        assert!(!ok && counts(&v, "threads") == [0, 0, 2], "{v}");
        for row in v["rows"].as_array().unwrap() {
            let why = row["reason"].as_str().unwrap();
            assert!(why.contains("not the id of its kind"), "{why}");
        }
        assert_eq!(fleet.written(), 0);
    }
    // Both ids are free for the threads that they fit.
    let (v, ok) = fleet.brings(&text(&[answered(q), talk(c)]), false).await;
    assert!(ok && counts(&v, "threads") == [2, 0, 0], "{v}");
}

#[tokio::test]
async fn an_open_question_stays_v2s() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    fleet.brings(&text(&[open(Q)]), false).await;
    let t = fleet.thread(Q).await;
    let mark = &t["messages"][1];
    assert_eq!(
        (&t["state"], &mark["sender"]),
        (&json!("open"), &json!("operator"))
    );
    assert!(
        mark["body"]
            .as_str()
            .unwrap()
            .contains("v2 takes the answer")
    );
    for (id, body) in [("r-1", accept(Q)), ("r-2", say(Q, "Well."))] {
        let refused = fleet.owner_says("console", id, body).await;
        assert!(refusal(&refused).contains("v2's until v2 is retired"));
    }
    // An old decision goes into it all the same, and stays when v2's answer comes in.
    let old = row("dec-1", Q, "Ask v2.", "20261130T080000Z");
    let file = text(&[open(Q), old]);
    let (v, _) = fleet.brings(&file, false).await;
    assert_eq!(
        (counts(&v, "threads"), counts(&v, "decisions")),
        ([0, 1, 0], [1, 0, 0])
    );
    let before = fleet.written();
    let (v, _) = fleet.brings(&file, false).await;
    assert_eq!(
        (counts(&v, "threads"), counts(&v, "decisions")),
        ([0, 1, 0], [0, 1, 0])
    );
    assert_eq!(fleet.written(), before);
    let (v, _) = fleet.brings(&text(&[answered(Q)]), false).await;
    assert_eq!(counts(&v, "threads"), [1, 0, 0]);
    let t = fleet.thread(Q).await;
    assert_eq!(
        (&t["state"], t["messages"].as_array().unwrap().len()),
        (&json!("answered"), 4)
    );
    assert_eq!(t["decisions"].as_array().unwrap().len(), 2);
    assert_eq!(
        counts(
            &fleet.brings(&text(&[answered(Q)]), false).await.0,
            "threads"
        ),
        [0, 1, 0]
    );
    // It is a thread as any other now.
    fleet.said("r-3", say(Q, "Thanks.")).await;

    // One that the operator closed here is not opened again by the same file.
    let second = text(&[open("q-00000002")]);
    fleet.brings(&second, false).await;
    let close = json!({ "way": "close", "item": { "id": "q-00000002" }, "reason": "over" });
    fleet
        .request("operator", "req.owner.override", "o-1", close)
        .await;
    assert_eq!(
        counts(&fleet.brings(&second, false).await.0, "threads"),
        [0, 1, 0]
    );
    // Nor by one with more words, which come in.
    let mut more = open("q-00000002");
    let word = json!({ "sender": "w7", "at": "20261202T100000Z", "body": "Any news?" });
    more["messages"].as_array_mut().unwrap().push(word);
    assert_eq!(
        counts(&fleet.brings(&text(&[more]), false).await.0, "threads"),
        [1, 0, 0]
    );
    let t = fleet.thread("q-00000002").await;
    let mut said = t["messages"].as_array().unwrap().iter();
    assert!(t["state"] == "closed" && said.any(|m| m["body"] == "Any news?"));
}

#[tokio::test]
async fn old_decisions_come_in_once() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let mut newer = row("dec-2", Q, "Every two weeks.", "20261203T080000Z");
    let mut of_day = row("", Q, "Weekly.", "20261202T080000Z");
    for field in ["id", "thread"] {
        of_day.as_object_mut().unwrap().remove(field);
    }
    of_day["day"] = json!("2026-12-02");
    // The id that the unit's command gives it: the same one always.
    let made = old::rows(&text(&[of_day.clone()])).remove(0).id;
    let c = hgl_ai_owner::model::conversation_id("day:2026-12-02", 0);
    newer["replaces"] = json!({ "thread": c, "id": made });
    // The newer one stands first in the file, and before its thread.
    let file = text(&[newer.clone(), of_day, answered(Q)]);
    for dry in [true, false] {
        let (v, ok) = fleet.brings(&file, dry).await;
        assert!(ok, "{dry}: {v}");
        let all = (counts(&v, "threads"), counts(&v, "decisions"));
        assert_eq!(all, ([1, 0, 0], [2, 0, 0]), "{dry}");
    }
    let day = fleet.thread(&c).await;
    assert_eq!(day["title"], "The terminal, 2 December 2026");
    assert_eq!(day["created_at"], "20261202T080000Z");
    let d = &day["decisions"][0];
    assert_eq!(
        (&d["by"], &d["line"]),
        (&json!("seat-a"), &json!("Weekly."))
    );
    assert_eq!(d["replaced_by"], json!({ "thread": Q, "id": "dec-2" }));
    // The link is on the message that the decision rests on.
    let m = &day["messages"][0];
    assert_eq!(
        (&d["message"], &m["at"]),
        (&m["id"], &json!("20261202T080000Z"))
    );
    assert_eq!(
        m["links"],
        json!([{ "to": "https://forge.example/tools/issues/7#issuecomment-1" },
            { "to": "tools#7" }])
    );
    assert_eq!(day["projects"], json!(["tools"]));
    // The terminal's words of that day go into the same conversation.
    let said = fleet
        .recorded("w-1", record("2026-12-02", "owner", "Weekly."))
        .await;
    assert_eq!(said, c);

    let before = fleet.written();
    let (v, ok) = fleet.brings(&file, false).await;
    assert!(ok && counts(&v, "decisions") == [0, 2, 0] && fleet.written() == before);
    // The owner strikes one: it stays struck.
    fleet.decides("s-1", strike(Q, "dec-2")).await;
    let (v, _) = fleet.brings(&file, false).await;
    assert_eq!(counts(&v, "decisions"), [0, 2, 0]);
    let struck = &fleet.thread(Q).await["decisions"][1];
    assert!(struck["struck_at"].is_string(), "{struck}");
    // An id that is taken, in this thread and by another, a thread and a day that are none.
    let mut line = newer.clone();
    line["line"] = json!("Never.");
    let elsewhere = row("dec-2", &c, "Every two weeks.", "20261203T080000Z");
    let nowhere = row("dec-3", "q-ffffffff", "x", "20261203T080000Z");
    let mut no_day = row("dec-4", Q, "x", "20261203T080000Z");
    no_day.as_object_mut().unwrap().remove("thread");
    no_day["day"] = json!("2026-02-30");
    let bad = text(&[line, elsewhere, nowhere, no_day]);
    for dry in [true, false] {
        let (v, ok) = fleet.brings(&bad, dry).await;
        assert!(!ok && counts(&v, "decisions") == [0, 0, 4], "{v}");
    }
    assert!(fleet.sent("note.").is_empty() && fleet.decided().len() == 1);
}

#[tokio::test]
async fn a_bad_row_holds_up_no_other() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let mut untitled = answered("q-00000002");
    untitled.as_object_mut().unwrap().remove("title");
    let mut no_link = row("dec-1", Q, "x", "20261203T080000Z");
    no_link.as_object_mut().unwrap().remove("link");
    let file = format!(
        "{}\n{{\"id\": \"q-0000\n{}\n{}\n\n{}\n",
        answered(Q),
        untitled,
        no_link,
        answered("q-00000003")
    );
    let (v, ok) = fleet.brings(&file, false).await;
    assert!(!ok);
    let rows = v["rows"].as_array().unwrap().iter();
    let mut rows: Vec<_> = rows
        .map(|r| (r["row"].as_u64().unwrap(), r["state"].as_str().unwrap()))
        .collect();
    rows.sort_unstable();
    let refused = "refused";
    assert_eq!(
        rows,
        [
            (1, "in"),
            (2, refused),
            (3, refused),
            (4, refused),
            (5, "in")
        ]
    );

    // As `thread show --json` prints them, one after another, and as a list.
    let pretty = [answered(Q), answered("q-00000003")];
    let shown: String = pretty.iter().map(|t| format!("{t:#}\n")).collect();
    for file in [shown, json!(pretty).to_string()] {
        assert_eq!(
            counts(&fleet.brings(&file, false).await.0, "threads"),
            [0, 2, 0]
        );
    }
    let console = json!({ "thread": answered("q-00000004") });
    let hub = fleet.bus.connect("console");
    let until = hub.clock().now() + Duration::hours(1);
    let asked = hub
        .request(Draft::new("req.owner.import", console), until)
        .await;
    assert!(asked.is_err(), "{asked:?}");
}

/// The hub is lost at each write in turn: the same file again finishes it, and no message is
/// lost or there twice.
#[tokio::test]
async fn a_stopped_import_goes_on() {
    let mut long = answered(Q);
    let said = |n: u32| {
        json!({ "sender": "w7", "at": "20261201T100000Z",
        "body": format!("message {n}") })
    };
    let all = long["messages"].as_array_mut().unwrap();
    all.extend((3..200).map(said));
    all[100]["body"] = json!("w".repeat(20 << 10));
    let mut newer = row("dec-2", Q, "Then so.", "20261203T080000Z");
    newer["replaces"] = json!({ "thread": Q, "id": "dec-1" });
    let file = text(&[
        long.clone(),
        row("dec-1", Q, "So.", "20261202T080000Z"),
        newer,
    ]);
    let opened = format!("doc.owner.opened.{Q}");
    let whole = format!("doc.owner.whole.{Q}.{}", made(Q, 70));
    let thread = format!("doc.owner.thread.{Q}");
    for (name, after) in [
        (&opened, 0),
        (&whole, 0),
        (&thread, 0),
        (&thread, 1),
        (&thread, 2),
        (&thread, 3),
    ] {
        let fleet = Fleet::new().await;
        fleet.bus.cut(name, after);
        let up = fleet.start().await;
        let (v, ok) = fleet.brings(&file, false).await;
        assert!(!ok, "{name} {after}: {v}");
        up.stop().await.unwrap();
        let _up = fleet.start().await;
        let (v, ok) = fleet.brings(&file, false).await;
        assert!(ok, "{name} {after}: {v}");
        let full = fleet.show(&["show", Q]).await.unwrap().value;
        let got = full["messages"].as_array().unwrap().iter();
        let got: Vec<_> = got.map(|m| m["body"].clone()).collect();
        let want = long["messages"].as_array().unwrap().iter();
        let want: Vec<_> = want.map(|m| m["body"].clone()).collect();
        assert_eq!((&got[..200], got.len()), (&want[..], 202), "{name} {after}");
        let decisions = full["decisions"].as_array().unwrap();
        assert_eq!(
            (decisions.len(), &decisions[1]["replaced_by"]["id"]),
            (3, &json!("dec-2"))
        );
        assert_eq!(
            counts(&fleet.brings(&file, false).await.0, "decisions"),
            [0, 2, 0]
        );
    }
}

/// The same where a later file has more words of a thread that is here.
#[tokio::test]
async fn a_stopped_update_goes_on() {
    let mut more = answered(Q);
    let late = json!({ "sender": "w7", "at": "20261202T100000Z", "body": "Landed." });
    more["messages"].as_array_mut().unwrap().push(late);
    let more = text(&[more]);
    for doc in ["thread", "opened"] {
        let fleet = Fleet::new().await;
        let up = fleet.start().await;
        fleet.brings(&text(&[answered(Q)]), false).await;
        fleet.bus.cut(&format!("doc.owner.{doc}.{Q}"), 0);
        let (v, ok) = fleet.brings(&more, false).await;
        assert!(!ok, "{doc}: {v}");
        up.stop().await.unwrap();
        let _up = fleet.start().await;
        for state in [[1, 0, 0], [0, 1, 0]] {
            let (v, _) = fleet.brings(&more, false).await;
            assert_eq!(counts(&v, "threads"), state, "{doc}: {v}");
            let t = fleet.thread(Q).await;
            let said = t["messages"].as_array().unwrap().iter();
            assert_eq!(said.filter(|m| m["body"] == "Landed.").count(), 1, "{doc}");
        }
    }
}

/// The dry run says of each row what the import then does, in the same words (designer2's
/// cases on #4124), and writes nothing. So do both for the same file again.
#[tokio::test]
async fn the_dry_run_says_what_the_import_does() {
    let of_day = |id: &str, line: &str, at: &str| {
        let mut r = row(id, Q, line, at);
        r.as_object_mut().unwrap().remove("thread");
        r["day"] = json!("2026-12-03");
        r
    };
    let day = hgl_ai_owner::model::conversation_id("day:2026-12-03", 0);
    let answer = hgl_ai_owner::model::decision_id(&format!("import:{Q}"));
    let with = |mut r: Value, thread: &str, id: &str| {
        r["replaces"] = json!({ "thread": thread, "id": id });
        r
    };
    let old = || of_day("dec-1", "Old.", "20261203T080000Z");
    let new = || of_day("dec-2", "New.", "20261203T090000Z");
    let in_thread = || row("dec-2", Q, "New.", "20261203T090000Z");
    let newer = || of_day("dec-3", "Newer.", "20261203T100000Z");
    // The rows, and why the last of them is refused.
    let cases = [
        (vec![answered(Q), with(new(), Q, &answer)], None),
        (vec![answered(Q), with(in_thread(), Q, &answer)], None),
        (vec![old(), with(new(), &day, "dec-1")], None),
        (
            vec![answered(Q), with(in_thread(), Q, "d-000000000000")],
            Some(format!("no decision d-000000000000 in {Q}")),
        ),
        (
            vec![answered(Q), old(), with(new(), Q, "dec-1")],
            Some(format!("no decision dec-1 in {Q}")),
        ),
        (
            vec![
                old(),
                with(new(), &day, "dec-1"),
                with(newer(), &day, "dec-1"),
            ],
            Some(format!("is replaced already, by {day}/dec-2")),
        ),
        (
            vec![
                answered(Q),
                with(in_thread(), Q, &answer),
                with(newer(), Q, &answer),
            ],
            Some(format!("is replaced already, by {Q}/dec-2")),
        ),
        // The id of an answer's decision, and one of another row, for something else.
        (
            vec![answered(Q), row(&answer, Q, "x", "20261203T080000Z")],
            Some(format!("{answer} is another decision, in {Q}")),
        ),
        (
            vec![answered(Q), old(), row("dec-1", Q, "x", "20261203T090000Z")],
            Some(format!("dec-1 is another decision, in {day}")),
        ),
    ];
    for (rows, why) in cases {
        let fleet = Fleet::new().await;
        let _up = fleet.start().await;
        let file = text(&rows);
        for again in [false, true] {
            let before = fleet.written();
            let (dry, dry_ok) = fleet.brings(&file, true).await;
            assert_eq!(fleet.written(), before);
            let (v, ok) = fleet.brings(&file, false).await;
            assert_eq!((&dry["rows"], dry_ok), (&v["rows"], ok), "{again}");
            assert_eq!(ok, why.is_none(), "{v}");
            let ends = v["rows"].as_array().unwrap();
            let (last, others) = ends.split_last().unwrap();
            let there = if again { "same" } else { "in" };
            assert!(others.iter().all(|r| r["state"] == there), "{v}");
            match &why {
                None => assert_eq!(last["state"], there, "{v}"),
                Some(why) => {
                    let said = last["reason"].as_str().unwrap();
                    assert!(said.contains(why), "{said}");
                }
            }
        }
    }
}

/// An open thread with 60 decisions, more than a record keeps: the mark is dropped too.
fn long_open() -> String {
    let mut rows = vec![open(Q)];
    rows.extend((0..60).map(|n| {
        let at = format!("20261202T0800{n:02}Z");
        row(&format!("dec-{n}"), Q, &format!("Line {n}."), &at)
    }));
    text(&rows)
}

/// The messages of its decisions, in their order.
fn long_lines() -> Vec<String> {
    let line = |n| format!("Decision dec-{n}: Line {n}.");
    (0..60).map(line).collect()
}

/// The messages of [`long_open`] once v2's answer is in.
fn long_answered() -> Vec<String> {
    let mut all = vec!["Why two?".to_owned()];
    all.extend(long_lines());
    all.extend(["Answer: accept a: The first", "Done in demo#13."].map(String::from));
    all
}

fn bodies(t: &Value) -> Vec<String> {
    let all = t["messages"].as_array().unwrap().iter();
    all.map(|m| m["body"].as_str().unwrap().to_owned())
        .collect()
}

/// More messages than a record keeps do not take the mark away: v3 still takes no answer.
#[tokio::test]
async fn a_long_open_thread_stays_v2s() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let (v, ok) = fleet.brings(&long_open(), false).await;
    assert!(ok, "{v}");
    let t = fleet.thread(Q).await;
    assert_eq!(
        (t["messages"].as_array().unwrap().len(), &t["older"]),
        (50, &json!(12))
    );
    let refused = fleet.owner_says("console", "r-1", accept(Q)).await;
    assert!(refusal(&refused).contains("v2's until v2 is retired"));
    // The record has dropped the mark. The same file changes nothing.
    let mark = hgl_ai_owner::import::mark_id(Q);
    let marked = |t: &Value| {
        let mut all = t["messages"].as_array().unwrap().iter();
        all.position(|m| m["id"] == json!(mark))
    };
    assert_eq!(marked(&t), None);
    let (v, _) = fleet.brings(&text(&[open(Q)]), false).await;
    assert_eq!(counts(&v, "threads"), [0, 1, 0]);
    let refused = fleet.owner_says("console", "r-2", say(Q, "Well.")).await;
    assert!(refusal(&refused).contains("v2's until v2 is retired"));
    // Each message is there once, in its order.
    let full = fleet.show(&["show", Q]).await.unwrap().value;
    assert_eq!(
        (marked(&full), &bodies(&full)[2..]),
        (Some(1), &long_lines()[..])
    );
    // v2's answer comes in as ever, and the mark is gone, also from what is read whole.
    fleet.brings(&text(&[answered(Q)]), false).await;
    let t = fleet.thread(Q).await;
    assert_eq!((&t["state"], &t["older"]), (&json!("answered"), &json!(14)));
    let full = fleet.show(&["show", Q]).await.unwrap().value;
    assert_eq!(bodies(&full), long_answered());
    assert!(full["older"].is_null());
    let find = json!({ "words": "\"line 0\"" });
    let found = fleet
        .request("console", "req.owner.find", "f-1", find)
        .await;
    assert_eq!(found.value.unwrap()["threads"][0]["id"], Q);
    fleet.said("r-3", say(Q, "Thanks.")).await;
}

/// The operator closed it here after the record had dropped the mark: it is still v2's.
#[tokio::test]
async fn a_long_thread_closed_here_stays_v2s() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    fleet.brings(&long_open(), false).await;
    let close = json!({ "way": "close", "item": { "id": Q }, "reason": "over" });
    fleet
        .request("operator", "req.owner.override", "o-1", close)
        .await;
    assert_eq!(fleet.thread(Q).await["state"], "closed");
    assert!(fleet.sent("note.").is_empty());
    let refused = fleet.owner_says("console", "r-1", say(Q, "Well.")).await;
    assert!(refusal(&refused).contains("v2's until v2 is retired"));
}

/// One that v2 closed is v2's no more, though the mark is still beside its record.
#[tokio::test]
async fn a_long_thread_closed_in_v2_is_v3s() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    fleet.brings(&long_open(), false).await;
    let mut closed = open(Q);
    closed["state"] = json!("closed");
    fleet.brings(&text(&[closed]), false).await;
    assert_eq!(fleet.thread(Q).await["state"], "closed");
    fleet.said("r-1", say(Q, "Thanks.")).await;
    // Also after an older file.
    fleet.brings(&text(&[open(Q)]), false).await;
    fleet.said("r-2", say(Q, "Again.")).await;
    let full = fleet.show(&["show", Q]).await.unwrap().value;
    let said = bodies(&full);
    assert_eq!((said.len(), &said[1..61]), (63, &long_lines()[..]));
}

/// The hub is lost while v2's answer comes into a long thread: until the record is written
/// each message is where it was, and the same file again finishes it.
#[tokio::test]
async fn a_stopped_answer_loses_no_message() {
    let second = hgl_ai_owner::model::derived("decision-message", "dec-11");
    // Longer than a record has it.
    let note = "w".repeat(20 << 10);
    let mut answer = answered(Q);
    answer["answer"]["note"] = json!(note);
    let answer = text(&[answer]);
    for doc in [
        format!("doc.owner.whole.{Q}.{second}"),
        format!("doc.owner.thread.{Q}"),
        format!("doc.owner.opened.{Q}"),
    ] {
        let fleet = Fleet::new().await;
        let up = fleet.start().await;
        fleet.brings(&long_open(), false).await;
        let before = fleet.show(&["show", Q]).await.unwrap().value;
        fleet.bus.cut(&doc, 0);
        let (v, ok) = fleet.brings(&answer, false).await;
        assert!(!ok, "{doc}: {v}");
        up.stop().await.unwrap();
        let _up = fleet.start().await;
        let now = fleet.show(&["show", Q]).await.unwrap().value;
        match doc.contains("opened") {
            // The answer is in, and nothing says any more that v2 takes it.
            true => assert_eq!(bodies(&now), long_answered()),
            false => assert_eq!(now, before, "{doc}"),
        }
        let (v, ok) = fleet.brings(&answer, false).await;
        assert!(ok && counts(&v, "threads") == [1, 0, 0], "{doc}: {v}");
        let full = fleet.show(&["show", Q]).await.unwrap().value;
        assert_eq!(bodies(&full), long_answered(), "{doc}");
        assert!(full["older"].is_null(), "{doc}");
        assert_eq!(full["answer"]["note"], json!(note), "{doc}");
        assert_eq!(full["decisions"].as_array().unwrap().len(), 61, "{doc}");
    }
}

/// A record of one message, and the operator closes the thread after v2's answer was stopped
/// on its way: no word is shown that did not come in, and the thread stays v2's until then.
#[tokio::test]
async fn a_stopped_answer_and_then_a_close() {
    let tuning = Tuning {
        messages_kept: 1,
        ..Tuning::default()
    };
    let words = ["Answer: accept a: The first", "Done in demo#13."];
    let closed = "closed by the operator: over";
    for after in [0, 1] {
        let fleet = Fleet::new().await;
        let live = Arc::new(Live::fixed(tuning));
        let _up = service::start(fleet.owner(), live).await.unwrap();
        fleet.brings(&text(&[open(Q)]), false).await;
        fleet.bus.cut(&format!("doc.owner.thread.{Q}"), after);
        let (v, ok) = fleet.brings(&text(&[answered(Q)]), false).await;
        assert!(!ok, "{after}: {v}");
        let close = json!({ "way": "close", "item": { "id": Q }, "reason": "over" });
        fleet
            .request("operator", "req.owner.override", "o-1", close)
            .await;
        // The words that came in, and then the close.
        let full = fleet.show(&["show", Q]).await.unwrap().value;
        let said = bodies(&full);
        assert!(said[1].contains("v2 takes the answer"), "{said:?}");
        let mut want = words[..after].to_vec();
        want.push(closed);
        assert_eq!(said[0], "Why two?");
        assert_eq!(said[2..], want, "{after}");
        let refused = fleet.owner_says("console", "r-1", say(Q, "Well.")).await;
        assert!(refusal(&refused).contains("v2's until v2 is retired"));

        let (v, ok) = fleet.brings(&text(&[answered(Q)]), false).await;
        assert!(ok, "{after}: {v}");
        let full = fleet.show(&["show", Q]).await.unwrap().value;
        let mut want = vec!["Why two?"];
        want.extend(&words[..after]);
        want.push(closed);
        want.extend(&words[after..]);
        assert_eq!(bodies(&full), want, "{after}");
        assert!(full["state"] == "answered" && full["older"].is_null());
    }
}

/// [`answered`] with `n` messages.
fn long(n: u32) -> Value {
    let mut t = answered(Q);
    let said = (3..n).map(
        |n| json!({ "sender": "w7", "at": "20261201T100000Z", "body": format!("message {n}") }),
    );
    t["messages"].as_array_mut().unwrap().extend(said);
    t
}

/// The first import of a long file is stopped, and that of a shorter one too: the long one
/// then still brings in all that it has.
#[tokio::test]
async fn a_long_file_after_two_stopped_ones() {
    for doc in ["opened", "thread"] {
        let fleet = Fleet::new().await;
        let _up = fleet.start().await;
        fleet.bus.cut(&format!("doc.owner.thread.{Q}"), 0);
        assert!(!fleet.brings(&text(&[long(150)]), false).await.1);
        fleet.bus.cut(&format!("doc.owner.{doc}.{Q}"), 0);
        assert!(!fleet.brings(&text(&[long(60)]), false).await.1);
        let (v, ok) = fleet.brings(&text(&[long(150)]), false).await;
        assert!(ok && counts(&v, "threads") == [1, 0, 0], "{doc}: {v}");
        let full = fleet.show(&["show", Q]).await.unwrap().value;
        let said = bodies(&full);
        assert_eq!((said.len(), &*said[149]), (150, "message 149"), "{doc}");
    }
}

/// Where a file needs more than one step, one that is refused writes none: its seat has no
/// name of a seat, or a part of the thread here cannot be read or is missing. The dry run
/// says the same, and the next row comes in.
#[tokio::test]
async fn a_refused_file_takes_no_step() {
    let tuning = Tuning {
        messages_kept: 1,
        ..Tuning::default()
    };
    for why in ["its seat", "cannot be read", "is not whole on the hub"] {
        let fleet = Fleet::new().await;
        let live = Arc::new(Live::fixed(tuning));
        let _up = service::start(fleet.owner(), live).await.unwrap();
        fleet.brings(&text(&[open(Q)]), false).await;
        let mut file = answered(Q);
        let hub = fleet.owner();
        match why {
            "its seat" => file["seat"] = json!("bad.name"),
            "cannot be read" => {
                let name = format!("doc.owner.decision.{Q}.dec-1");
                hub.doc_create(&name, json!({ "of": "?" })).await.unwrap();
            }
            _ => {
                let name = format!("doc.owner.whole.{Q}.{}", made(Q, 0));
                let doc = hub.doc_get(&name).await.unwrap().unwrap();
                hub.doc_delete(&name, doc.revision).await.unwrap();
            }
        }
        let written = || {
            let all = fleet.bus.writes().into_iter();
            all.filter(|w| w.name.contains(Q)).count()
        };
        let before = (fleet.thread(Q).await, written());
        let file = text(&[file, answered("q-00000002")]);
        let (dry, _) = fleet.brings(&file, true).await;
        // Again, it is refused as before and is no repeat.
        for next in ["in", "same"] {
            let (v, ok) = fleet.brings(&file, false).await;
            assert!(!ok, "{v}");
            let rows = &v["rows"];
            assert_eq!(rows[0]["state"], "refused", "{v}");
            assert!(rows[0]["reason"].as_str().unwrap().contains(why), "{v}");
            assert_eq!(rows[1]["state"], next, "{v}");
            if next == "in" {
                assert_eq!(&dry["rows"], rows, "{why}");
            }
            assert_eq!((fleet.thread(Q).await, written()), before, "{why}");
        }
    }
}

/// A first import is stopped before its record, and an older and shorter file comes in: none
/// of the words that only the longer one had is shown.
#[tokio::test]
async fn a_shorter_file_after_a_stopped_one() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    fleet.bus.cut(&format!("doc.owner.thread.{Q}"), 0);
    assert!(!fleet.brings(&text(&[long(150)]), false).await.1);
    let mut rows = vec![long(60)];
    rows.extend((0..60).map(|n| {
        let at = format!("20261202T0800{n:02}Z");
        row(&format!("dec-{n}"), Q, &format!("Line {n}."), &at)
    }));
    let (v, ok) = fleet.brings(&text(&rows), false).await;
    assert!(ok, "{v}");
    let full = fleet.show(&["show", Q]).await.unwrap().value;
    let said = bodies(&full);
    assert_eq!((said.len(), &said[60..]), (120, &long_lines()[..]));
    assert_eq!(said[59], "message 59");
    // The longer one brings its words after all, in more than one step.
    let (v, ok) = fleet.brings(&text(&[long(150)]), false).await;
    assert!(ok, "{v}");
    let full = fleet.show(&["show", Q]).await.unwrap().value;
    let said = bodies(&full);
    let want: Vec<_> = (60..150).map(|n| format!("message {n}")).collect();
    assert_eq!((said.len(), &said[120..]), (210, &want[..]));
}

/// A file from before the answer, after one that had it.
#[tokio::test]
async fn an_older_file_takes_no_answer_back() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    for file in [open(Q), answered(Q)] {
        fleet.brings(&text(&[file]), false).await;
    }
    let before = fleet.thread(Q).await;
    let (v, _) = fleet.brings(&text(&[open(Q)]), false).await;
    assert_eq!(counts(&v, "threads"), [1, 0, 0]);
    let t = fleet.thread(Q).await;
    for field in ["state", "answer", "messages", "decisions", "updated_at"] {
        assert_eq!(t[field], before[field], "{field}");
    }
    fleet.said("r-1", say(Q, "Thanks.")).await;
}

/// v2 knows no proposals: more of its words leave those that wait here.
#[tokio::test]
async fn a_later_file_keeps_the_proposals() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    fleet.brings(&text(&[answered(Q)]), false).await;
    up.stop().await.unwrap();
    let hub = fleet.owner();
    let name = format!("doc.owner.thread.{Q}");
    let doc = hub.doc_get(&name).await.unwrap().unwrap();
    let mut t = doc.value;
    let waiting = json!([{ "id": "p-1", "at": "20261202T080000Z", "act": "task",
        "sentence": "File a task.", "state": "waiting" }]);
    t["proposals"] = waiting.clone();
    hub.doc_update(&name, t, doc.revision).await.unwrap();
    let _up = fleet.start().await;
    let mut more = answered(Q);
    let late = json!({ "sender": "w7", "at": "20261202T100000Z", "body": "Landed." });
    more["messages"].as_array_mut().unwrap().push(late);
    let (v, _) = fleet.brings(&text(&[more]), false).await;
    assert_eq!(counts(&v, "threads"), [1, 0, 0]);
    let now = fleet.thread(Q).await;
    assert_eq!(now["messages"].as_array().unwrap().len(), 4);
    assert_eq!(now["proposals"], waiting);
}
