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
fn closing_references_follow_forgejo_keywords() {
    let refs = |body: &str| closing_refs("o/r", body);
    assert_eq!(
        refs("closes #1\nFIXED: #2 (resolve #3)"),
        [
            IssueRef::new("o/r", 1),
            IssueRef::new("o/r", 2),
            IssueRef::new("o/r", 3)
        ]
    );
    assert_eq!(
        refs("Fixes Other/Repo#9."),
        [IssueRef::new("other/repo", 9)]
    );
    for none in [
        "refs #1",
        "closes#1",
        "preclose #1",
        "closes #1a",
        "closes #0",
        "closes ../x#1",
        "",
    ] {
        assert!(refs(none).is_empty(), "{none:?}");
    }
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
