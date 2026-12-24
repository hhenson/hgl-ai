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
    assert_eq!((asked.kind, asked.v), (FIND, 1));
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
        &["x", "--closed"],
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
