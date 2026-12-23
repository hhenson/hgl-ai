use super::*;
use chrono::FixedOffset;

fn body(args: &[&str]) -> Result<Value> {
    let zone = FixedOffset::east_opt(3600).unwrap();
    parse(&[&["issues", "find"], args].concat(), &zone)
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
    for args in [&["issues"][..], &["help", "issues"], &["issues", "list"]] {
        assert!(parse(args, &Utc).unwrap_err().is::<Usage>(), "{args:?}");
    }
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
