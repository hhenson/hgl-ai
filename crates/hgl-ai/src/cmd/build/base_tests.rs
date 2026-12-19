//! The base a pushed request takes at admission (hgl-ai#2497, r26).

use super::*;

const MAIN: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";

fn job() -> BuildJob {
    let id = "20261219-140000-abcdef";
    serde_json::from_value(serde_json::json!({
        "v": hgl_ai_proto::build::BUILD_VERSION,
        "id": id,
        "repo": "hgl-ai",
        "head": HEAD,
        "issue": 2497,
        "recipe_rev": 3,
        "keep_going": false,
        "reply_to": hgl_ai_proto::build::reply_seat(id).unwrap(),
        "requester": "w29@linux192",
    }))
    .unwrap()
}

fn main() -> request::DefaultBase {
    request::DefaultBase {
        branch: "main".into(),
        sha: MAIN.into(),
    }
}

/// Admit `job` as `build run` does, with the checkout's branch and default head given.
fn admit(
    job: &mut BuildJob,
    base: Option<&str>,
    recipe_rev: Option<u64>,
    branch: Option<&str>,
    default: Option<request::DefaultBase>,
) -> anyhow::Result<Option<request::DefaultBase>> {
    admit_request_base(
        job,
        base,
        recipe_rev,
        || branch.map(str::to_owned),
        || default,
    )
}

#[test]
fn a_task_branch_pull_request_is_sent_onto_the_default_head() {
    let mut j = job();
    let chosen = admit(&mut j, None, None, Some("task"), Some(main())).unwrap();
    assert_eq!(chosen, Some(main()));
    assert_eq!(j.base.as_deref(), Some(MAIN));
}

#[test]
fn base_none_a_revision_run_and_excluded_kinds_read_nothing_and_keep_no_base() {
    let unread = |j: &mut BuildJob, base: Option<&str>, rev: Option<u64>| {
        admit_request_base(
            j,
            base,
            rev,
            || panic!("branch read"),
            || panic!("default read"),
        )
        .unwrap()
    };
    let mut j = job();
    assert_eq!(unread(&mut j, Some(request::NO_BASE), None), None);
    // `--recipe-rev` with no `--steps` names every step of the revision (r26).
    assert_eq!(unread(&mut j, None, Some(7)), None);
    assert_eq!(j.base, None);
    let kinds: [fn(&mut BuildJob); 5] = [
        |j| j.steps = Some(vec!["fmt".into()]),
        |j| j.verdict = Some("linux".into()),
        |j| j.measurement = true,
        |j| j.worktree = true,
        |j| j.base = Some("release".into()),
    ];
    for (i, set) in kinds.iter().enumerate() {
        let mut j = job();
        set(&mut j);
        let before = j.clone();
        assert_eq!(unread(&mut j, None, None), None, "kind {i}");
        assert_eq!(j, before, "kind {i}");
    }
    // A revision run naming its steps is a named-step job as well.
    let mut j = job();
    j.steps = Some(vec!["fmt".into()]);
    assert_eq!(unread(&mut j, None, Some(7)), None);
}

#[test]
fn a_pull_request_with_no_readable_default_head_exits_3() {
    let mut j = job();
    let e = admit(&mut j, None, None, Some("task"), None).unwrap_err();
    assert_eq!(crate::cmd::exit_code_for(&e), 3, "{e:#}");
    assert!(format!("{e:#}").contains("`--base none`"), "{e:#}");
    assert_eq!(j.base, None);
}

#[test]
fn the_default_branch_itself_with_no_pull_request_stays_a_full_build() {
    let mut j = job();
    j.issue = 0;
    assert_eq!(
        admit(&mut j, None, None, Some("main"), Some(main())).unwrap(),
        None
    );
    assert_eq!(j.base, None);
    // Off it (or detached), it is based.
    let chosen = admit(&mut j, None, None, None, Some(main())).unwrap();
    assert_eq!((chosen, j.base.as_deref()), (Some(main()), Some(MAIN)));
}

#[test]
fn origin_names_the_repository_whatever_its_case() {
    assert!(same_repo("Demo-Repo", "demo-repo"));
    assert!(same_repo("demo_Lib", "DEMO_lib"));
    assert!(!same_repo("demo-repo", "demo-lib"));
}
