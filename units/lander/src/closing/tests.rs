//! v2's tests of the rule, on commits, and what the forge was seen to do.
use super::*;
use crate::standing::Unmet;

const FULL: &str = "acme/demo";
const SHA: &str = "abcdef1234567890abcdef1234567890abcdef12";

/// Why these commit messages are refused for task 12.
fn refusals(messages: &[&str]) -> Option<String> {
    let commits: Vec<_> = messages
        .iter()
        .map(|m| (SHA.to_owned(), (*m).to_owned()))
        .collect();
    let e = check(FULL, 12, &commits).err()?;
    assert!(e.downcast_ref::<Unmet>().is_some_and(Unmet::is_end));
    Some(e.to_string())
}

fn refusal(message: &str) -> Option<String> {
    refusals(&[message])
}

#[test]
fn another_issue_than_the_task_is_refused_with_its_commit_and_phrase() {
    assert_eq!(
        refusal("Fix the parser. Fixes #99").unwrap(),
        "commit abcdef123456 would close #99, which is not the task: \"Fixes #99\""
    );
    // The task of another repository is another issue.
    assert_eq!(
        refusal("Resolves team/demo#12").unwrap(),
        "commit abcdef123456 would close team/demo#12, which is not the task: \
         \"Resolves team/demo#12\""
    );
    let both = refusals(&["Fixes #12", "Fixes #7", "Closes #8, closes #9"]).unwrap();
    for issue in ["#7", "#8", "#9"] {
        assert!(both.contains(&format!("would close {issue},")), "{both}");
    }
    assert_eq!(both.matches("commit ").count(), 3, "{both}");
}

#[test]
fn the_task_may_be_closed() {
    for message in [
        "Fix bug\n\nCloses #12.",
        "Closes acme/demo#12",
        "FIXED Acme/Demo#12",
        "Fixes: #12",
        "fixes https://forge.example/forge/acme/demo/issues/12",
        "No functional change, closes #12.",
        "Does not touch the cache; closes #12.\n\nNo functional change, closes #12.",
    ] {
        assert_eq!(refusal(message), None, "{message}");
    }
}

#[test]
fn a_negated_keyword_is_refused_also_for_the_task() {
    assert_eq!(
        refusal("One step; it does not close #12 yet").unwrap(),
        "commit abcdef123456 would close #12 by a negated keyword: \"it does not close #12\""
    );
    for message in [
        "We are not planning right now to fix #12 in this commit.",
        "This doesn't fix #12",
        "Never closes #12",
        "Does not reopen #12",
    ] {
        let why = refusal(message).unwrap();
        assert!(why.contains("by a negated keyword"), "{message}: {why}");
    }
}

#[test]
fn a_reopen_keyword_is_always_refused() {
    assert_eq!(
        refusal("reopens #12").unwrap(),
        "commit abcdef123456 would reopen #12: \"reopens #12\""
    );
    for message in ["Reopen #99", "Reopened team/tools#5"] {
        let why = refusal(message).unwrap();
        assert!(why.contains("would reopen"), "{message}: {why}");
    }
}

#[test]
fn a_mention_that_the_forge_does_not_act_on_passes() {
    for message in [
        "",
        "Part of #99. See team/tools#5. For #7. Fixes a bug in the parser.",
        // hgl-ai#1787: no owner, and a later item after one keyword.
        "Closes demo#99",
        "Reopens demo#99",
        "Fixes #12, #98, #99",
        "Fixes issue #99",
        "Fixes (#99)",
        "Fixes\n#99",
        "prefixes #99",
        "_fixes #99",
        "Fixes #99abc",
        "Fixes /acme/demo/issues/99",
        "Fixes <https://forge.example/acme/demo/issues/99>",
        "Fixesacme/demo#99",
        "Fixes #0",
        "Fixes #99999999999999999999999",
    ] {
        assert_eq!(refusal(message), None, "{message}");
    }
}

/// Forgejo 15.0.12 closed an issue on each of these in a pushed commit.
#[test]
fn each_form_that_the_forge_was_seen_to_act_on_is_refused() {
    for message in [
        "a Fixes #99",
        "Fixes: #99",
        "Fix acme/demo#99",
        "Fixes #99, #12",
        "Closes !99",
        "fixes acme/demo!99",
        "(fixes #99)",
        "[fixes #99]",
        "FIXED #99.",
        "fixes #99;",
        "Fixes #99: more",
        "```\nFixes #99\n```",
        "fixes #099",
        "fixes acme/demo#0099",
        "more\rfixes #99",
        "bad \u{fffd} byte fixes #99",
        "fixes http://127.0.0.1:3000/acme/demo/issues/99",
        "Fixes https://forge.example/forge/acme/demo/pulls/99.",
        "fixes: https://forge.example/acme/demo/issues/099",
    ] {
        let why = refusal(message).unwrap_or_else(|| panic!("{message} passed"));
        assert!(why.contains("would close #99,"), "{message}: {why}");
    }
}
