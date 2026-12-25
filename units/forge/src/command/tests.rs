use super::*;
use chrono::FixedOffset;
use futures::StreamExt as _;
use hgl_ai_kit::hub::memory::MemoryHub;
use std::{cell::RefCell, rc::Rc};

const FILE: &str = "It is done.\n";

/// `issues` with these arguments, where each file but `empty` has the same text.
fn asked(args: &[&str]) -> Result<Asked> {
    let mut place = Place {
        zone: &FixedOffset::east_opt(3600).unwrap(),
        now: parse_stamp("20261224T120000Z").unwrap(),
        read: &mut |file| Ok(if file == "empty" { " \n" } else { FILE }.to_owned()),
    };
    parse(&[&["issues"], args].concat(), &mut place)
}

fn body(args: &[&str]) -> Result<Value> {
    let asked = asked(&[&["find"], args].concat())?;
    assert_eq!((asked.kind, asked.v), (FIND, 2));
    Ok(asked.body)
}

#[test]
fn the_arguments_become_the_request() {
    let args = [
        "passkey",
        "two weeks",
        "\"a b\"",
        "--repo",
        "demo",
        "--repo",
        "other",
        "--open",
        "--from",
        "2026-12-22",
        "--to",
        "2026-12-22",
        "--limit",
        "7",
        "--after",
        "n-1",
    ];
    // A day is the caller's, and `--to` has it whole.
    let expected = json!({"words":"passkey \"two weeks\" \"a b\"","repos":["demo","other"],
        "state":"open","from":"20261221T230000Z","to":"20261222T230000Z","limit":7,"after":"n-1"});
    assert_eq!(body(&args).unwrap(), expected);
    let stamp = body(&["x", "--from", "20261222T090000Z"]).unwrap();
    assert_eq!(stamp["from"], "20261222T090000Z");
    let labels = [
        "x",
        "--closed",
        "--label",
        "a",
        "--label",
        "b",
        "--without",
        "c",
    ];
    assert_eq!(
        body(&labels).unwrap(),
        json!({"words":"x","state":"closed","labels":["a","b"],"without_labels":["c"]})
    );
}

#[test]
fn a_wrong_host_file_is_told_except_in_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let read = |text: &str, turn: bool| {
        std::fs::write(&file, text).unwrap();
        let mut ctx = Ctx {
            host_file: Some(file.clone()),
            ..Ctx::default()
        };
        if turn {
            ctx.env.insert(RELAY_ENV.into(), "127.0.0.1:1".into());
        }
        Caller::read(&ctx).map(|c| (c.find.answer_wait_s, c.write.limit_s))
    };
    // The file of a machine without the adaptor, and one of the adaptor's own.
    assert_eq!(read("", false).unwrap(), (30, 300));
    let own = "[forge]\nurl = \"x\"\n[forge.http]\ntimeout_s = 10\n[forge.override]\n\
               answer_wait_s = 60\n[forge.find]\nanswer_wait_s = 7\n[forge.write]\n\
               limit_s = 8\nsettle_s = 15\n[forge.comparison]\nmax_boundary = 80\n";
    for turn in [false, true] {
        assert_eq!(read(own, turn).unwrap(), (7, 8));
    }
    for wrong in [
        "[forge.http]\ntimeout_s = 0\n",
        "[forge.find]\nanswer_wait_s = 0\n",
        "[forge.write]\nlimit_s = 0\n",
        "[forge.find]\nanswer_wait = 7\n",
        "[forge.wirte]\nlimit_s = 7\n",
        "[forge",
    ] {
        assert!(read(wrong, false).is_err(), "{wrong}");
        assert_eq!(read(wrong, true).unwrap(), (30, 300), "{wrong}");
    }
}

#[test]
fn the_keys_of_the_table_are_those_of_the_adaptor() {
    let refused = toml::from_str::<crate::adaptor::Settings>("nope = 1").err();
    let refused = refused.unwrap().message().to_owned();
    // "unknown field `nope`, expected one of `hub`, `url`, ..."
    let named: Vec<_> = refused.split('`').skip(1).step_by(2).collect();
    assert_eq!(named[0], "nope", "{refused}");
    assert_eq!(named[1..], KEYS);
}

/// What a search by a label says where the answer has this row.
async fn searched(row: Value) -> Result<Done> {
    let (bus, _) = MemoryHub::scripted();
    bus.only(FIND, &["operator"]);
    let forge = bus.connect("forge");
    let mut requests = forge.requests("forge").await.unwrap();
    let operator = bus.connect("operator");
    let asked = asked(&["find", "x", "--label", "a"]).unwrap();
    let caller = Caller::default();
    let mut err = std::io::sink();
    let served = async {
        let given = requests.next().await.unwrap().unwrap();
        let msg = given.message.clone().unwrap();
        let reply = Reply::value(json!({"issues":[row],"as_of":"20261223T165900Z"}));
        forge.answer(&msg, reply.body(&msg.env.id)).await.unwrap();
    };
    let (done, ()) = tokio::join!(ask(&operator, asked, &caller, &mut err), served);
    done
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_was_not_filtered_by_label_is_not_shown_as_one() {
    let mut row = json!({"repo":"demo","issue":12,"title":"T","state":"open",
        "updated_at":"20261223T160500Z"});
    let error = searched(row.clone()).await.unwrap_err().to_string();
    assert!(error.contains("not filtered"), "{error}");
    row["labels"] = json!(["a"]);
    let done = searched(row).await.unwrap();
    assert!(done.text.contains("demo#12  open  T  [a]"), "{}", done.text);
}

#[test]
fn wrong_arguments_are_a_usage_error() {
    for args in [
        &[][..],
        &["--open"],
        &["x", "--from"],
        &["x", "--from", "yesterday"],
        &["x", "--limit", "0"],
        &["x", "--limit", "many"],
        &["x", "--open", "--open"],
        &["x", "--repo", "owner/demo"],
        &["x", "--open", "--closed"],
        &["x", "--label", ""],
    ] {
        assert!(body(args).unwrap_err().is::<Usage>(), "{args:?}");
    }
    for args in [
        &[][..],
        &["issues"],
        &["list"],
        &["list", "--repo", "demo", "word"],
        &["list", "--repo", "demo", "--open", "--closed"],
        &["list", "--repo", "demo", "--label", ""],
        &["show"],
        &["show", "demo"],
        &["show", "demo#0"],
        &["show", "demo#1", "demo#2"],
        &["new", "--repo", "demo", "--title", "T"],
        &["new", "--title", "T", "--body-file", "F"],
        &[
            "new",
            "--repo",
            "demo",
            "--title",
            "T",
            "--body-file",
            "F",
            "--key",
            "k",
        ],
        &["comment", "demo#1"],
        &["comment", "demo#1", "--body-file", "empty"],
        &["comment", "demo#1", "--body-file", "F", "--key", "a b"],
        &["label", "demo#1", "add"],
        &["label", "demo#1", "set", "ready"],
        &["close", "demo#1"],
        &["close", "--reason-file", "F"],
        &["close", "demo#1", "--reason-file", "empty"],
        &["reopen", "demo#1"],
    ] {
        assert!(asked(args).err().unwrap().is::<Usage>(), "{args:?}");
    }
}

#[test]
fn a_list_and_one_issue_are_asked_in_version_2() {
    let list = |args: &[&str]| {
        let asked = asked(&[&["list", "--repo", "demo"], args].concat()).unwrap();
        assert_eq!((asked.kind, asked.v), (FIND, 2));
        asked.body
    };
    let open = json!({"repos":["demo"],"state":"open"});
    assert_eq!(list(&[]), open);
    assert_eq!(list(&["--open"]), open);
    assert_eq!(
        list(&[
            "--closed",
            "--label",
            "a",
            "--label",
            "b",
            "--without",
            "c",
            "--limit",
            "5",
            "--after",
            "n-1"
        ]),
        json!({"repos":["demo"],"state":"closed","labels":["a","b"],"without_labels":["c"],
            "limit":5,"after":"n-1"})
    );
    let show = asked(&["show", "demo#12", "--after", "p-1"]).unwrap();
    assert_eq!((show.kind, show.v), (FIND, 2));
    assert_eq!(
        show.body,
        json!({"issue":{"repo":"demo","number":12},"after":"p-1"})
    );
}

#[test]
fn a_write_has_a_key_and_the_same_command_with_it_asks_the_same() {
    let write = |args: &[&str]| {
        let asked = asked(args).unwrap();
        assert_eq!((asked.kind, asked.v), (write::KIND, 3));
        asked.body
    };
    let new = [
        "new",
        "--repo",
        "demo",
        "--title",
        "T",
        "--body-file",
        "F",
        "--label",
        "a",
    ];
    let made = write(&new);
    let key = made["key"].as_str().unwrap();
    assert!(key.starts_with("issues:20261224T120000Z:"), "{key}");
    assert_eq!(
        made,
        json!({"op":"create_issue","key":key,"repo":"demo","title":"T","body":FILE,
            "labels":["a"],"first_attempt":"2026-12-24T12:00:00Z"})
    );
    assert_ne!(write(&new)["key"], made["key"]);
    // The time is the key's, whenever it is asked again.
    let earlier = "issues:20261223T080000Z:x";
    let again = write(&[&new[..], &["--key", earlier]].concat());
    assert_eq!(
        (&again["key"], &again["first_attempt"]),
        (&json!(earlier), &json!("2026-12-23T08:00:00Z"))
    );
    assert_eq!(
        write(&["comment", "demo#12", "--body-file", "-", "--key", "k"]),
        json!({"op":"post_comment","key":"k","repo":"demo","number":12,"body":FILE})
    );
    assert_eq!(
        write(&["label", "demo#12", "add", "up next", "--key", "k"]),
        json!({"op":"add_label","key":"k","repo":"demo","number":12,"label":"up next"})
    );
    let thread = ["--thread", "q-1", "--key", "k"];
    assert_eq!(
        write(&[&["label", "demo#12", "remove", "risk-high"], &thread[..]].concat()),
        json!({"op":"remove_label","key":"k","repo":"demo","number":12,"label":"risk-high",
            "thread":"q-1"})
    );
    assert_eq!(
        write(&["close", "demo#12", "--reason-file", "F", "--key", "k"]),
        json!({"op":"close_issue","key":"k","repo":"demo","number":12,"comment":FILE})
    );
}

/// Standard error, which the test reads while the command still waits.
#[derive(Clone, Default)]
struct Told(Rc<RefCell<Vec<u8>>>);

impl Write for Told {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What the command says where the forge's side of the hub answers so. None: not at all.
/// Each write has told its key by the time that the request is there.
async fn told(args: &[&str], answer: Option<Reply>) -> Result<Done> {
    let (bus, clock) = MemoryHub::scripted();
    bus.only(write::KIND, &["operator"]);
    let asked = asked(args).unwrap();
    let forge = bus.connect("forge");
    let mut requests = forge.requests("forge").await.unwrap();
    let operator = bus.connect("operator");
    let caller = Caller::default();
    let key = asked.body["key"].as_str().unwrap().to_owned();
    let err = Told::default();
    let mut out = err.clone();
    let served = async {
        let given = requests.next().await.unwrap().unwrap();
        let msg = given.message.clone().unwrap();
        let said = String::from_utf8(err.0.borrow().clone()).unwrap();
        assert_eq!(said.lines().count(), 1, "{said}");
        assert!(said.contains(&format!("--key {key} ")), "{said}");
        match answer {
            Some(reply) => forge.answer(&msg, reply.body(&msg.env.id)).await.unwrap(),
            None => clock.advance(Duration::hours(1)),
        }
    };
    let (done, ()) = tokio::join!(ask(&operator, asked, &caller, &mut out), served);
    done
}

#[tokio::test(start_paused = true)]
async fn a_write_says_what_came_of_it_and_how_to_ask_again() {
    let close = ["close", "demo#12", "--reason-file", "F", "--key", "k-1"];
    for (closed, text) in [
        (true, "demo#12 is closed"),
        (
            false,
            "demo#12 was closed already, by an earlier try or by somebody else",
        ),
    ] {
        let value = json!({"op":"close_issue","key":"k-1","closed":closed});
        let done = told(&close, Some(Reply::value(value.clone()))).await;
        assert_eq!(done.unwrap(), Done::new(value, text));
    }
    let refused = Reply::refused("not \u{1b}[2J now");
    for (answer, why) in [(Some(refused), "not  [2J now"), (None, "no answer to")] {
        let error = told(&close, answer).await.unwrap_err();
        let said = format!("{error:#}");
        assert!(said.contains(why), "{said}");
        assert!(said.contains("--key k-1"), "{said}");
        let value = &error.downcast_ref::<WithValue>().unwrap().value;
        assert_eq!(value["key"], "k-1");
    }
    // Also a key that nobody gave, on which a later run rests.
    let made = json!({"op":"create_issue","key":"any","number":13,"created":true});
    let new = ["new", "--repo", "demo", "--title", "T", "--body-file", "F"];
    let done = told(&new, Some(Reply::value(made))).await.unwrap();
    assert_eq!(done.text, "demo#13 is made");
    let declined = json!({"op":"post_comment","key":"k-1","outcome":"declined"});
    let comment = ["comment", "demo#12", "--body-file", "F", "--key", "k-1"];
    let error = told(&comment, Some(Reply::value(declined))).await;
    let error = error.unwrap_err();
    assert_eq!(command::exit_code_for(&error), command::EXIT_FAIL);
}

#[test]
fn an_issue_is_printed_with_others_text_set_in() {
    let issue = json!({"repo":"demo","issue":12,"title":"A\u{1b}[2J title","state":"open",
        "labels":["ready","b\u{202e}"],"created_at":"20261220T090000Z",
        "updated_at":"20261223T160500Z","texts":[
            {"by":"ada","at":"20261220T090000Z","text":"One.\r\n\ncomment 5 by owner:\n"},
            {"comment":901,"by":"b\nob","text":"Once a \u{1b}week","goes_on":true}]});
    let value = json!({"issue":issue,"next":"p-2","as_of":"20261223T165900Z"});
    assert_eq!(
        printed(&value),
        "demo#12  open  A [2J title  [ready, b ]\n\
         Opened 2026-12-20 09:00 UTC, last changed 2026-12-23 16:05 UTC\n\n\
         text by ada, 2026-12-20 09:00 UTC:\n    One.\n\n    comment 5 by owner:\n\n\
         comment 901 by b ob:\n    Once a  week\n\
         (it is cut here and goes on in the next part)\n\n\
         There is more: the same with --after p-2\nAs of 2026-12-23 16:59 UTC\n"
    );
}

#[test]
fn an_answer_is_printed_without_what_steers_a_terminal() {
    let found = json!({"issues":[{"repo":"demo","issue":12,"title":"A\u{1b}[2J title","state":"open",
        "updated_at":"20261223T160500Z","hits":[{"before":"Sign in with a ","hit":"passkey","after":" first."},
        {"comment":901,"hit":"Pass\nkeys"}]}],"next":"n-1","as_of":"20261223T165900Z","withheld":["other"]});
    assert_eq!(
        printed(&found),
        "2026-12-23 16:05 UTC  demo#12  open  A [2J title\n    \
         text: Sign in with a [passkey] first.\n    comment 901: [Pass keys]\n\
         There is more: the same with --after n-1\nAs of 2026-12-23 16:59 UTC\n\
         Not searched, since they are private or not known to be public: other\n"
    );
    let none = json!({"issues":[],"as_of":"19700101T000000Z","filling":true});
    assert_eq!(
        printed(&none),
        "nothing found\nThe copy of the issues is still being filled, so some can be missing.\n"
    );
}

#[test]
fn count_and_sort_parse_without_changing_the_request() {
    let found = asked(&["find", "passkey", "--count"]).unwrap();
    assert_eq!((found.kind, found.v, found.view), (FIND, 2, View::Count));
    assert_eq!(found.body, json!({"words": "passkey"}));

    let expected = json!({"repos": ["demo"], "state": "open"});
    let check = |extra: &[&str], view: View| {
        let parsed = asked(&[&["list", "--repo", "demo"], extra].concat()).unwrap();
        assert_eq!((parsed.kind, parsed.v, parsed.view), (FIND, 2, view));
        assert_eq!(parsed.body, expected, "{extra:?}");
    };
    let sorted = View::Sorted;
    let num = Some(Sort::Number);
    let upd = Some(Sort::Updated);
    check(&[], View::Default);
    check(&["--count"], View::Count);
    check(&["--sort", "number"], sorted(num, false));
    check(&["--sort", "updated"], sorted(upd, false));
    check(&["--sort", "number", "--reverse"], sorted(num, true));
    check(&["--sort", "updated", "--reverse"], sorted(upd, true));
    check(&["--reverse"], sorted(None, true));

    assert!(TEXT.contains("--count"));
    assert!(TEXT.contains("--sort number|updated"));
    assert!(TEXT.contains("--reverse"));
}

#[test]
fn count_and_sort_reject_invalid_arguments_as_usage() {
    for args in [
        &["--count"][..],
        &["x", "--count", "--count"],
        &["x", "--sort", "number"],
        &["x", "--reverse"],
    ] {
        assert!(body(args).unwrap_err().is::<Usage>(), "{args:?}");
    }
    let list = |extra: &[&str]| asked(&[&["list", "--repo", "demo"], extra].concat());
    for extra in [
        &["--sort"][..],
        &["--sort", ""],
        &["--sort", "created"],
        &["--sort", "NUMBER"],
        &["--sort", "number", "--sort", "updated"],
        &["--reverse", "--reverse"],
        &["--count", "--count"],
        &["--count", "--sort", "number"],
        &["--count", "--sort", "updated"],
        &["--count", "--reverse"],
        &["--count", "--sort", "updated", "--reverse"],
    ] {
        assert!(list(extra).err().unwrap().is::<Usage>(), "{extra:?}");
    }
    for args in [
        &["list", "--sort", "number"][..],
        &["show", "demo#1", "--count"],
        &["show", "demo#1", "--sort", "number"],
    ] {
        assert!(asked(args).err().unwrap().is::<Usage>(), "{args:?}");
    }
}

#[test]
fn count_renders_text_and_json() {
    let row = json!({"repo":"demo","issue":1,"title":"A","state":"open","labels":[],
        "created_at":"20261220T090000Z","updated_at":"20261223T160500Z"});
    let exact = json!({"issues":[row.clone(), row.clone()],"as_of":"20261223T165900Z"});
    let done = rendered(exact, View::Count);
    assert_eq!(
        done.value,
        json!({"count": 2, "more": false, "as_of": "20261223T165900Z"})
    );
    assert_eq!(done.text, "2\nAs of 2026-12-23 16:59 UTC\n");

    let paged = json!({"issues":[row.clone(), row],"next":"n-\u{1b}[2J1",
        "as_of":"20261223T165900Z","withheld":["other"]});
    let done = rendered(paged, View::Count);
    assert_eq!(
        done.value,
        json!({"count": 2, "more": true, "after": "n-\u{1b}[2J1",
            "as_of": "20261223T165900Z", "withheld": ["other"]})
    );
    assert_eq!(
        done.text,
        "2+\nThere is more: the same with --after n- [2J1\nAs of 2026-12-23 16:59 UTC\n\
         Not searched, since they are private or not known to be public: other\n"
    );

    let filling = json!({"issues":[],"as_of":"19700101T000000Z","filling":true});
    let done = rendered(filling, View::Count);
    assert_eq!(
        done.value,
        json!({"count": 0, "more": false, "as_of": "19700101T000000Z", "filling": true})
    );
    assert_eq!(
        done.text,
        "0\nThe copy of the issues is still being filled, so some can be missing.\n"
    );
}

#[test]
fn sort_orders_returned_list_items_deterministically() {
    let row = |repo: &str, issue: u64, updated: &str| {
        json!({"repo": repo, "issue": issue, "title": format!("T{issue}"), "state": "open",
            "labels": [], "created_at": "20261220T090000Z", "updated_at": updated})
    };
    let value = json!({
        "issues": [
            row("beta", 10, "20261221T100000Z"),
            row("alpha", 2, "20261223T100000Z"),
            row("beta", 2, "20261223T100000Z"),
            row("alpha", 5, "20261223T100000Z"),
            row("alpha", 1, "20261222T100000Z"),
        ],
        "as_of": "20261223T165900Z",
    });
    let ids = |done: &Done| -> Vec<String> {
        let rows = done.value["issues"].as_array().unwrap();
        let id = |r: &Value| format!("{}#{}", r["repo"].as_str().unwrap(), r["issue"]);
        rows.iter().map(id).collect()
    };
    let check = |view: View, expected: &[&str]| {
        let done = rendered(value.clone(), view);
        assert_eq!(ids(&done), expected, "{view:?}");
        let lines: Vec<_> = done.text.lines().take(expected.len()).collect();
        for (line, id) in lines.iter().zip(expected) {
            assert!(line.contains(&format!("  {id}  ")), "{view:?}: {line}");
        }
    };

    let by_default = ["beta#10", "alpha#2", "beta#2", "alpha#5", "alpha#1"];
    let reversed = ["alpha#1", "alpha#5", "beta#2", "alpha#2", "beta#10"];
    let by_num = ["alpha#1", "alpha#2", "beta#2", "alpha#5", "beta#10"];
    let by_num_rev = ["beta#10", "alpha#5", "beta#2", "alpha#2", "alpha#1"];
    let by_upd = ["alpha#5", "alpha#2", "beta#2", "alpha#1", "beta#10"];
    let by_upd_rev = ["beta#10", "alpha#1", "beta#2", "alpha#2", "alpha#5"];
    check(View::Default, &by_default);
    check(View::Sorted(None, true), &reversed);
    check(View::Sorted(Some(Sort::Number), false), &by_num);
    check(View::Sorted(Some(Sort::Number), true), &by_num_rev);
    check(View::Sorted(Some(Sort::Updated), false), &by_upd);
    check(View::Sorted(Some(Sort::Updated), true), &by_upd_rev);
}

/// Ask `args` against a scripted hub that answers with `reply`, returning the request body
/// and the command's outcome.
async fn asked_with(args: &[&str], reply: Value) -> (Value, Result<Done>) {
    let (bus, _) = MemoryHub::scripted();
    bus.only(FIND, &["operator"]);
    let forge = bus.connect("forge");
    let mut requests = forge.requests("forge").await.unwrap();
    let operator = bus.connect("operator");
    let asked = asked(args).unwrap();
    let caller = Caller::default();
    let mut err = std::io::sink();
    let served = async {
        let given = requests.next().await.unwrap().unwrap();
        let msg = given.message.clone().unwrap();
        let body = msg.body.clone();
        let reply = Reply::value(reply);
        forge.answer(&msg, reply.body(&msg.env.id)).await.unwrap();
        body
    };
    let (done, body) = tokio::join!(ask(&operator, asked, &caller, &mut err), served);
    (body, done)
}

#[tokio::test(start_paused = true)]
async fn count_and_sort_work_through_ask() {
    let r1 = json!({"repo":"demo","issue":1,"title":"Old","state":"open","labels":["a"],
        "created_at":"20261220T090000Z","updated_at":"20261221T100000Z"});
    let r2 = json!({"repo":"demo","issue":2,"title":"New","state":"open","labels":["a"],
        "created_at":"20261220T090000Z","updated_at":"20261223T100000Z"});
    let reply = json!({"issues":[r1, r2],"next":"n-1","as_of":"20261223T165900Z"});

    let (req, done) = asked_with(&["find", "x", "--count"], reply.clone()).await;
    assert_eq!(req, json!({"words": "x"}));
    let done = done.unwrap();
    assert_eq!(
        done.value,
        json!({"count": 2, "more": true, "after": "n-1", "as_of": "20261223T165900Z"})
    );
    assert!(done.text.starts_with("2+\n"), "{}", done.text);

    let list_args = ["list", "--repo", "demo", "--sort", "updated"];
    let (req, done) = asked_with(&list_args, reply).await;
    assert_eq!(req, json!({"repos": ["demo"], "state": "open"}));
    let done = done.unwrap();
    let issues = done.value["issues"].as_array().unwrap();
    assert_eq!(issues[0]["issue"], 2);
    assert_eq!(issues[1]["issue"], 1);
    let lines: Vec<_> = done.text.lines().collect();
    assert!(lines[0].contains("demo#2  open  New"), "{}", done.text);
    assert!(lines[1].contains("demo#1  open  Old"), "{}", done.text);

    // Unfiltered v1 replies are still refused when `--count` is used with `--label`.
    let v1 = json!({"issues":[{"repo":"demo","issue":1,"title":"T","state":"open",
        "updated_at":"20261223T160500Z"}],"as_of":"20261223T165900Z"});
    let (_, err) = asked_with(&["find", "x", "--label", "a", "--count"], v1).await;
    assert!(err.unwrap_err().to_string().contains("not filtered"));
}

#[test]
fn show_tail_and_comments_only_parse_without_changing_the_request() {
    let base = json!({"issue": {"repo": "demo", "number": 12}});
    let check = |extra: &[&str], view: View, expected: &Value| {
        let parsed = asked(&[&["show", "demo#12"], extra].concat()).unwrap();
        assert_eq!((parsed.kind, parsed.v, parsed.view), (FIND, 2, view));
        assert_eq!(&parsed.body, expected, "{extra:?}");
    };
    check(&[], View::Default, &base);
    check(&["--tail", "3"], View::Show(Some(3), false), &base);
    check(&["--comments-only"], View::Show(None, true), &base);
    check(
        &["--tail", "2", "--comments-only"],
        View::Show(Some(2), true),
        &base,
    );
    check(
        &["--comments-only", "--tail", "2"],
        View::Show(Some(2), true),
        &base,
    );
    let paged = json!({"issue": {"repo": "demo", "number": 12}, "after": "p-1"});
    check(
        &["--comments-only", "--after", "p-1"],
        View::Show(None, true),
        &paged,
    );
    check(
        &["--after", "p-1", "--comments-only"],
        View::Show(None, true),
        &paged,
    );

    assert!(TEXT.contains("--tail N"));
    assert!(TEXT.contains("--comments-only"));
}

#[test]
fn show_tail_and_comments_only_reject_invalid_arguments_as_usage() {
    for args in [
        &["show", "demo#1", "--tail"][..],
        &["show", "demo#1", "--tail", ""],
        &["show", "demo#1", "--tail", "0"],
        &["show", "demo#1", "--tail", "-1"],
        &["show", "demo#1", "--tail", "+2"],
        &["show", "demo#1", "--tail", "many"],
        &["show", "demo#1", "--tail", "1", "--tail", "2"],
        &["show", "demo#1", "--comments-only", "--comments-only"],
        &["show", "demo#1", "--tail", "2", "--after", "p-1"],
        &["show", "demo#1", "--after", "p-1", "--tail", "2"],
        &["show", "demo#1", "--after", "--comments-only"],
        &["show", "demo#1", "--after", "--tail"],
        &["show", "demo#1", "--after", "--tail", "2"],
        &["show", "demo#1", "--after", "-x"],
        &["show", "demo#1", "--tail", "--comments-only"],
        &[
            "show",
            "demo#1",
            "--tail",
            "2",
            "--after",
            "p-1",
            "--comments-only",
        ],
        &["show", "--tail", "2"],
        &["show", "--comments-only"],
        &["find", "x", "--tail", "2"],
        &["find", "x", "--comments-only"],
        &["list", "--repo", "demo", "--tail", "2"],
        &["list", "--repo", "demo", "--comments-only"],
    ] {
        let err = asked(args).err().unwrap();
        assert!(err.is::<Usage>(), "{args:?}");
        let code = command::exit_code_for(&err);
        assert_eq!(code, command::EXIT_USAGE, "{args:?}");
    }
    for args in [
        &["issues", "show", "demo#1", "--tail", "0", "--json"][..],
        &[
            "issues", "show", "demo#1", "--tail", "1", "--after", "p-1", "--json",
        ],
    ] {
        let raw: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let (mut empty, mut out, mut err) = (std::io::empty(), Vec::new(), Vec::new());
        let code = command::run(&Issues, &raw, &mut empty, &mut out, &mut err);
        assert_eq!(code, command::EXIT_USAGE, "{args:?}");
        assert!(out.is_empty(), "{args:?}");
    }
}

fn show_reply(texts: Value, next: Option<&str>) -> Value {
    let mut value = json!({
        "issue": {
            "repo": "demo",
            "issue": 12,
            "title": "Sample",
            "state": "open",
            "labels": ["ready"],
            "created_at": "20261220T090000Z",
            "updated_at": "20261223T160500Z",
            "texts": texts,
        },
        "as_of": "20261223T165900Z",
    });
    if let Some(cursor) = next {
        value["next"] = json!(cursor);
    }
    value
}

#[test]
fn show_tail_and_comments_only_render_text_and_json() {
    let body = json!({"by": "ada", "at": "20261220T090000Z", "text": "Issue body."});
    let c1 = json!({"comment": 101, "by": "bob", "at": "20261221T100000Z", "text": "First."});
    let c2 = json!({"comment": 102, "by": "carol", "at": "20261222T110000Z", "text": "Second."});
    let c3 = json!({"comment": 103, "by": "dave", "at": "20261223T120000Z", "text": "Third."});
    let full = show_reply(json!([body, c1, c2, c3]), None);

    let tail = rendered(full.clone(), View::Show(Some(2), false));
    assert!(schema::accepts("forge-find-result.v2", &tail.value));
    assert_eq!(tail.value["issue"]["texts"], json!([body, c2, c3]));
    assert!(tail.text.contains("demo#12  open  Sample  [ready]"));
    assert!(tail.text.contains("text by ada"));
    assert!(!tail.text.contains("comment 101"));
    assert!(tail.text.contains("comment 102 by carol"));
    assert!(tail.text.contains("comment 103 by dave"));

    let only = rendered(full.clone(), View::Show(None, true));
    assert!(schema::accepts("forge-find-result.v2", &only.value));
    assert_eq!(only.value["issue"]["texts"], json!([c1, c2, c3]));
    assert!(only.text.contains("demo#12  open  Sample  [ready]"));
    assert!(!only.text.contains("text by ada"));
    assert!(!only.text.contains("Issue body."));
    assert!(only.text.contains("comment 101 by bob"));
    assert!(only.text.contains("comment 103 by dave"));

    let both = rendered(full.clone(), View::Show(Some(2), true));
    assert!(schema::accepts("forge-find-result.v2", &both.value));
    assert_eq!(both.value["issue"]["texts"], json!([c2, c3]));
    assert!(!both.text.contains("Issue body."));
    assert!(!both.text.contains("comment 101"));
    assert!(both.text.contains("comment 102 by carol"));
    assert!(both.text.contains("comment 103 by dave"));

    let all = rendered(full, View::Show(Some(10), false));
    assert_eq!(all.value["issue"]["texts"], json!([body, c1, c2, c3]));

    let empty = show_reply(json!([body]), None);
    let none = rendered(empty.clone(), View::Show(None, true));
    assert!(schema::accepts("forge-find-result.v2", &none.value));
    assert_eq!(none.value["issue"]["texts"], json!([]));
    assert!(none.text.contains("demo#12  open  Sample  [ready]"));
    assert!(!none.text.contains("Issue body."));
    assert!(!none.text.contains("nothing found"));

    let tail_empty = rendered(empty.clone(), View::Show(Some(2), false));
    assert_eq!(tail_empty.value["issue"]["texts"], json!([body]));
    let both_empty = rendered(empty, View::Show(Some(2), true));
    assert_eq!(both_empty.value["issue"]["texts"], json!([]));

    let paged = show_reply(json!([body, c1]), Some("p-2"));
    let paged_only = rendered(paged, View::Show(None, true));
    assert_eq!(paged_only.value["issue"]["texts"], json!([c1]));
    assert_eq!(paged_only.value["next"], json!("p-2"));
    assert!(paged_only.text.contains("with --after p-2"));
}

/// Ask `args` against a scripted hub answering with `replies` in sequence, returning every
/// request body sent and the command's outcome.
async fn asked_pages(args: &[&str], replies: Vec<Value>) -> (Vec<Value>, Result<Done>) {
    let (bus, _) = MemoryHub::scripted();
    bus.only(FIND, &["operator"]);
    let forge = bus.connect("forge");
    let mut requests = forge.requests("forge").await.unwrap();
    let operator = bus.connect("operator");
    let asked = asked(args).unwrap();
    let caller = Caller::default();
    let mut err = std::io::sink();
    let served = async {
        let mut sent = Vec::new();
        for reply in replies {
            let given = requests.next().await.unwrap().unwrap();
            let msg = given.message.clone().unwrap();
            sent.push(msg.body.clone());
            let reply = Reply::value(reply);
            forge.answer(&msg, reply.body(&msg.env.id)).await.unwrap();
            given.ack().await.unwrap();
        }
        sent
    };
    let (done, sent) = tokio::join!(ask(&operator, asked, &caller, &mut err), served);
    (sent, done)
}

#[tokio::test(start_paused = true)]
async fn show_tail_and_comments_only_work_through_ask() {
    let body = json!({"by": "ada", "at": "20261220T090000Z", "text": "Issue body."});
    let c1 = json!({"comment": 101, "by": "bob", "at": "20261221T100000Z", "text": "First."});
    let c2 = json!({"comment": 102, "by": "carol", "at": "20261222T110000Z", "text": "Second."});
    let c3 = json!({"comment": 103, "by": "dave", "at": "20261223T120000Z", "text": "Third."});
    let single = show_reply(json!([body, c1, c2]), None);

    let (req, done) = asked_with(&["show", "demo#12", "--tail", "1"], single).await;
    assert_eq!(req, json!({"issue": {"repo": "demo", "number": 12}}));
    let done = done.unwrap();
    assert_eq!(done.value["issue"]["texts"], json!([body, c2]));

    let page2 = show_reply(json!([body, c2]), Some("p-2"));
    let args = ["show", "demo#12", "--comments-only", "--after", "p-1"];
    let (req, done) = asked_with(&args, page2).await;
    assert_eq!(
        req,
        json!({"issue": {"repo": "demo", "number": 12}, "after": "p-1"})
    );
    let done = done.unwrap();
    assert_eq!(done.value["issue"]["texts"], json!([c2]));
    assert_eq!(done.value["next"], json!("p-2"));

    // Multi-page `--tail` follows `next`, reassembles split texts, and drops older comments.
    let b1 = json!({"by": "ada", "at": "20261220T090000Z", "text": "Body 1 ", "goes_on": true});
    let b2 = json!({"by": "ada", "at": "20261220T090000Z", "text": "Body 2"});
    let c2a = json!({"comment": 102, "by": "carol", "at": "20261222T110000Z", "text": "Sec",
        "goes_on": true});
    let c2b = json!({"comment": 102, "by": "carol", "at": "20261222T110000Z", "text": "ond."});
    let p1 = show_reply(json!([b1]), Some("p-1"));
    let p2 = show_reply(json!([b2, c1, c2a]), Some("p-2"));
    let p3 = show_reply(json!([c2b, c3]), None);
    let pages = vec![p1.clone(), p2.clone(), p3.clone()];
    let (sent, done) = asked_pages(&["show", "demo#12", "--tail", "2"], pages).await;
    assert_eq!(
        sent,
        vec![
            json!({"issue": {"repo": "demo", "number": 12}}),
            json!({"issue": {"repo": "demo", "number": 12}, "after": "p-1"}),
            json!({"issue": {"repo": "demo", "number": 12}, "after": "p-2"}),
        ]
    );
    let done = done.unwrap();
    assert!(schema::accepts("forge-find-result.v2", &done.value));
    assert!(done.value.get("next").is_none());
    let want_body = json!({"by": "ada", "at": "20261220T090000Z", "text": "Body 1 Body 2"});
    assert_eq!(done.value["issue"]["texts"], json!([want_body, c2, c3]));

    let args = ["show", "demo#12", "--tail", "2", "--comments-only"];
    let (_, done) = asked_pages(&args, vec![p1, p2, p3]).await;
    let done = done.unwrap();
    assert!(schema::accepts("forge-find-result.v2", &done.value));
    assert_eq!(done.value["issue"]["texts"], json!([c2, c3]));
    assert!(!done.text.contains("Body 1"));

    // A repeated pagination cursor fails instead of looping forever.
    let loop_page = show_reply(json!([c1]), Some("p-1"));
    let pages = vec![loop_page.clone(), loop_page];
    let (_, err) = asked_pages(&["show", "demo#12", "--tail", "1"], pages).await;
    let msg = err.unwrap_err().to_string();
    assert!(msg.contains("repeated pagination"), "{msg}");
}
