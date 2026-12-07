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

/// A listed file as the files endpoint gives it, with its counts.
fn listed(path: &str, from: Option<&str>, counts: (u64, u64)) -> DiffFileStat {
    DiffFileStat {
        path: path.into(),
        previous_path: from.map(String::from),
        status: if from.is_some() {
            "renamed"
        } else {
            "modified"
        }
        .into(),
        additions: counts.0,
        deletions: counts.1,
    }
}

fn assert_incomplete(r: Result<Vec<FilePatch>>) {
    assert!(matches!(r, Err(Error::IncompleteComparison(_))), "{r:?}");
}

/// A pull request diff is split by file into each listed file's hunks and counts; a rename
/// and a binary file match by their header; anything unmatched is incomplete (#838).
#[test]
fn a_pull_request_diff_splits_into_each_listed_files_patch() {
    let diff = "diff --git a/src/a.rs b/src/a.rs\n\
        index 1..2 100644\n\
        --- a/src/a.rs\n\
        +++ b/src/a.rs\n\
        @@ -1,2 +1,2 @@\n \
        fn a() {}\n\
        -fn b() {}\n\
        ++++ added\n\
        diff --git a/old name.rs b/new name.rs\n\
        similarity index 100%\n\
        rename from old name.rs\n\
        rename to new name.rs\n\
        diff --git a/logo.png b/logo.png\n\
        Binary files a/logo.png and b/logo.png differ\n";
    let files = || {
        vec![
            listed("src/a.rs", None, (1, 1)),
            listed("new name.rs", Some("old name.rs"), (0, 0)),
            // Whatever the forge counts for a binary file, its section has no lines.
            listed("logo.png", None, (3, 0)),
        ]
    };
    let patches = split_patches(diff, files()).unwrap();
    assert_eq!(
        patches[0].patch.as_deref(),
        Some("@@ -1,2 +1,2 @@\n fn a() {}\n-fn b() {}\n++++ added")
    );
    assert_eq!((patches[0].additions, patches[0].deletions), (1, 1));
    assert_eq!(patches[1].previous_path.as_deref(), Some("old name.rs"));
    assert_eq!(
        (patches[1].patch.as_deref(), patches[1].additions),
        (None, 0)
    );
    assert_eq!(patches[2].patch, None);

    let incomplete = assert_incomplete;
    // A listed file the diff does not show.
    let mut more = files();
    more.push(listed("src/b.rs", None, (0, 0)));
    incomplete(split_patches(diff, more));
    // A file the diff shows and the list does not.
    incomplete(split_patches(diff, files()[..2].to_vec()));
    // A section repeated, or text before the first one.
    incomplete(split_patches(
        &format!("{diff}diff --git a/logo.png b/logo.png\n"),
        files(),
    ));
    incomplete(split_patches(&format!("warning: x\n{diff}"), files()));
}

/// Git quotes a path with special characters (`quote_c_style`): a header naming one is
/// matched in either quoting, beside a plain one (#838, r6 on #1232).
#[test]
fn a_quoted_path_matches_its_listed_file() {
    assert_eq!(git_quoted("a/plain name.rs", true), None);
    assert_eq!(
        git_quoted("a/quote\"name.rs", true).as_deref(),
        Some(r#""a/quote\"name.rs""#)
    );
    assert_eq!(
        git_quoted("a/caf\u{e9}\\x\t.rs", true).as_deref(),
        Some(r#""a/caf\303\251\\x\t.rs""#)
    );
    assert_eq!(
        git_quoted("a/caf\u{e9}.rs", false),
        None,
        "core.quotePath off writes UTF-8 plain"
    );
    let hunk = "@@ -0,0 +1 @@\n+x\n";
    let diff = format!(
        "diff --git \"a/quote\\\"name.rs\" \"b/quote\\\"name.rs\"\n\
         new file mode 100644\n\
         --- /dev/null\n\
         +++ \"b/quote\\\"name.rs\"\n{hunk}\
         diff --git \"a/caf\\303\\251.rs\" \"b/caf\\303\\251.rs\"\n{hunk}\
         diff --git a/plain.rs b/plain.rs\n{hunk}"
    );
    let files = vec![
        listed("quote\"name.rs", None, (1, 0)),
        listed("caf\u{e9}.rs", None, (1, 0)),
        listed("plain.rs", None, (1, 0)),
    ];
    let patches = split_patches(&diff, files).unwrap();
    assert_eq!(patches.len(), 3);
    assert!(
        patches
            .iter()
            .all(|p| p.patch.as_deref() == Some("@@ -0,0 +1 @@\n+x"))
    );
    assert_eq!(patches[0].path, "quote\"name.rs");
}

/// Every hunk must hold the lines its header declares, and each file's patch the lines the
/// forge counts for it: a cut-short last hunk or a lost last hunk is incomplete (#838, r6).
#[test]
fn a_truncated_patch_is_incomplete() {
    let first = "diff --git a/a.rs b/a.rs\n@@ -1 +1 @@\n-a\n+b\n";
    let files = || vec![listed("a.rs", None, (1, 1)), listed("b.rs", None, (2, 0))];
    let whole = format!("{first}diff --git a/b.rs b/b.rs\n@@ -1,0 +2,2 @@\n+c\n+d\n");
    let patches = split_patches(&whole, files()).unwrap();
    assert_eq!((patches[1].additions, patches[1].deletions), (2, 0));
    // The last hunk declares two added lines and holds one, the forge counting two.
    assert_incomplete(split_patches(
        &format!("{first}diff --git a/b.rs b/b.rs\n@@ -1,0 +2,2 @@\n+c\n"),
        files(),
    ));
    // The same, its header agreeing with the cut: the forge's count still has two.
    assert_incomplete(split_patches(
        &format!("{first}diff --git a/b.rs b/b.rs\n@@ -1,0 +2 @@\n+c\n"),
        files(),
    ));
    // The listed file's section is there, its only hunk gone.
    assert_incomplete(split_patches(
        &format!("{first}diff --git a/b.rs b/b.rs\nindex 1..2 100644\n--- a/b.rs\n+++ b/b.rs\n"),
        files(),
    ));
    // A hunk running past its header, or holding a line no hunk has.
    assert_incomplete(split_patches(
        &format!("{first}diff --git a/b.rs b/b.rs\n@@ -1,0 +2,2 @@\n+c\n+d\n+e\n"),
        files(),
    ));
    assert_incomplete(split_patches(
        &format!("{first}diff --git a/b.rs b/b.rs\n@@ -1,0 +2,2 @@\n+c\nd\n"),
        files(),
    ));
    // Cut short in its trailing context: the counts agree, the hunk's header does not.
    let context = |tail: &str| {
        format!("{first}diff --git a/b.rs b/b.rs\n@@ -1,2 +1,4 @@\n x\n+c\n+d\n{tail}")
    };
    assert!(split_patches(&context(" y\n"), files()).is_ok());
    assert_incomplete(split_patches(&context(""), files()));
    // Cut inside its last added line (r6 on #1232): the fragment would count as the line.
    let long = "diff --git a/c.rs b/c.rs\n@@ -0,0 +1 @@\n+long_final_line\n";
    let one = || vec![listed("c.rs", None, (1, 0))];
    let patches = split_patches(long, one()).unwrap();
    assert_eq!(
        patches[0].patch.as_deref(),
        Some("@@ -0,0 +1 @@\n+long_final_line")
    );
    assert_incomplete(split_patches(
        &long[..long.len() - "_final_line\n".len()],
        one(),
    ));
    assert_incomplete(split_patches(&long[..long.len() - 1], one()));
    // A missing-newline marker is not a line of the file.
    let marked = format!(
        "{first}diff --git a/b.rs b/b.rs\n@@ -1,0 +2,2 @@\n+c\n+d\n\\ No newline at end of file\n"
    );
    assert!(split_patches(&marked, files()).is_ok());
}
