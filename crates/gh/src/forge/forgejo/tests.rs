//! The Forgejo provider's private helpers.

use super::*;

fn entry(path: &str, mode: &str, kind: &str, c: char) -> TreeEntry {
    TreeEntry {
        path: path.into(),
        mode: mode.into(),
        sha: c.to_string().repeat(40),
        kind: kind.into(),
    }
}

#[test]
fn tree_ids_match_git() {
    // `git hash-object -t tree /dev/null`
    assert_eq!(
        git_tree_id(&[]).unwrap(),
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    );
    // `git mktree --missing`, given in a different order: Git sorts a tree as `name/`.
    let entries = [
        entry("vendor", "160000", "commit", '5'),
        entry("src-run.sh", "100755", "blob", '3'),
        entry("src", "040000", "tree", '2'),
        entry("link", "120000", "blob", '4'),
        entry("README.md", "100644", "blob", '1'),
    ];
    assert_eq!(
        git_tree_id(&entries).unwrap(),
        "88d5e0b54963f23b11ea658ec44a85e6f7dd6aaa"
    );
    for bad in [
        entry("a/b", "100644", "blob", '1'),
        entry("a", "100600", "blob", '1'),
        entry("", "100644", "blob", '1'),
    ] {
        assert!(git_tree_id(&[bad]).is_err());
    }
}

#[test]
fn reference_candidates_cover_every_form_forgejo_parses() {
    let refs = |text: &str| {
        let mut out = BTreeSet::new();
        reference_candidates("o/r", text, &mut out);
        out.into_iter().collect::<Vec<_>>()
    };
    assert_eq!(
        refs("closes#1, see !2 and Other/Repo#9: https://forge.test/x/o2/r2/pulls/3"),
        [
            IssueRef::new("o/r", 1),
            IssueRef::new("o/r", 2),
            IssueRef::new("o/r", 9),
            IssueRef::new("o2/r2", 3),
            IssueRef::new("other/repo", 9),
        ]
    );
    // A prefix that is not a repository still yields this repository's number.
    assert_eq!(refs("../x#4"), [IssueRef::new("o/r", 4)]);
    assert!(refs("#0 none here").is_empty());
}

#[test]
fn the_last_recorded_action_from_this_pull_request_decides() {
    let x = |id: u64, action: &str, repo: &str, n: u64| {
        serde_json::json!({"id": id, "ref_action": action,
            "ref_issue": {"number": n, "repository": {"full_name": repo}}})
    };
    let got = |events: Vec<Value>| recorded_action(&events, "o/r", 7).unwrap();
    assert_eq!(got(vec![x(1, "closes", "O/R", 7)]), Some(true));
    assert_eq!(
        got(vec![x(2, "reopens", "o/r", 7), x(1, "closes", "o/r", 7)]),
        Some(false)
    );
    assert_eq!(
        got(vec![x(1, "closes", "o/r", 8), x(2, "closes", "x/r", 7)]),
        None
    );
    assert_eq!(
        got(vec![x(1, "none", "o/r", 7), x(2, "neutered", "o/r", 7)]),
        None
    );
    // An actionable reference without its source is an error, not someone else's.
    let no_repo =
        vec![serde_json::json!({"id": 3, "ref_action": "closes", "ref_issue": {"number": 7}})];
    assert!(recorded_action(&no_repo, "o/r", 7).is_err());
    let no_number = vec![x(3, "reopens", "o/r", 0)];
    assert!(recorded_action(&no_number, "o/r", 7).is_err());
    // A mention without an action needs no source.
    assert_eq!(
        got(vec![serde_json::json!({"id": 4, "ref_action": "none"})]),
        None
    );
    let no_id = vec![serde_json::json!({"ref_action": "closes",
        "ref_issue": {"number": 7, "repository": {"full_name": "o/r"}}})];
    assert!(recorded_action(&no_id, "o/r", 7).is_err());
}

#[test]
fn file_statuses_use_the_port_vocabulary() {
    for (forgejo, port) in [
        ("deleted", "removed"),
        ("changed", "modified"),
        ("added", "added"),
        ("renamed", "renamed"),
    ] {
        assert_eq!(file_status(forgejo), port);
    }
}

#[test]
fn line_counts_match_git_numstat() {
    let n = |a: &str, b: &str| line_counts(a.as_bytes(), b.as_bytes(), 1 << 20).unwrap();
    assert_eq!(n("a\nb\nc\n", "a\nB\nc\n"), (1, 1));
    assert_eq!(n("a\nb", "a\nb\n"), (1, 1));
    assert_eq!(n("", "x\ny\n"), (2, 0));
    assert_eq!(n("x\ny\n", ""), (0, 2));
    assert_eq!(n("a\nb\nc\nd\n", "b\nc\nd\na\n"), (1, 1));
    assert_eq!(n("same\n", "same\n"), (0, 0));
    // Past the cell budget after trimming the common prefix and suffix: not counted.
    let many = |c: char| (0..2000).map(|i| format!("{c}{i}\n")).collect::<String>();
    assert_eq!(
        line_counts(many('a').as_bytes(), many('b').as_bytes(), 1_000_000),
        None
    );
    assert!(is_binary(b"ab\0c") && !is_binary(b"abc"));
}
