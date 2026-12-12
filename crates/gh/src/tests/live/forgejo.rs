//! Gate and landing scenarios shared by the live suites.
use super::*;
use crate::forge::http::Method;
use crate::testutil::forgejo::{Fixture, Hook, Repo};

pub(super) fn gate(s: &crate::Settings, repo: &str) -> Fixture {
    let fx = Fixture::with_settings(s.clone(), &[repo]);
    fx.api.set(Repo::gate_pull);
    fx
}

/// As in auto_land_fixture, use a same-repository pull with a complete diff and task.
pub(super) fn auto_land(r: &mut Repo, n: u64, head: &str, main: &str) {
    r.main = main.into();
    r.pull(n, head).branch = Some("codex/980-format-patterns".into());
    r.issue(980);
    r.change_file(n, "src/lib.rs", "", "change");
}

/// Landing writes to a second bare repository and then to the forge. Read the actual
/// head and base from the returned repositories when preparing receipts.
pub(super) fn mergeable() -> (
    Fixture,
    std::sync::Arc<crate::testutil::forgejo::git::Repos>,
) {
    use crate::testutil::forgejo::git::Repos;
    let mut fx = Fixture::new(&["alpha"]);
    fx.s.pins.clear();
    let repos = std::sync::Arc::new(Repos::new());
    fx.s.resolved_repos.get_mut("alpha").unwrap().clone_url = repos.forge.display().to_string();
    fx.s.landing_mirrors
        .insert("alpha".into(), repos.mirror.display().to_string());
    let cred = fx.s.repo_credentials.get_mut("alpha").unwrap();
    cred.role = Some("lander".into());
    cred.landing_token_file.clone_from(&cred.token_file);
    fx.api.set(|r| {
        r.local = Some(repos.clone());
        r.issue(980);
        let pr = r.pull(7, &repos.head(7));
        pr.branch = Some("codex/980-format-patterns".into());
        // Keep the stored diff and its advertised base together when landing advances main.
        pr.base = Some(repos.base.clone());
        pr.diff =
            crate::testutil::forgejo::git::git(&repos.forge, &["diff", &repos.base, &pr.head]);
        pr.diff.push('\n');
        pr.files = vec![
            serde_json::json!({"filename":"b.txt","status":"added","additions":1,"deletions":0}),
        ];
    });
    (fx, repos)
}

/// An external landing is visible after exactly `open` entry reads.
pub(super) fn entry_reads(open: usize) -> Fixture {
    let fx = gate(&settings(), "alpha");
    fx.api.change_on_read("pulls/7", open + 1, |r| {
        r.pulls.get_mut(&7).unwrap().merged = Some(MERGE.into());
        r.parents
            .insert(MERGE.into(), vec![r.main.clone(), HEAD.into()]);
        r.main = MERGE.into();
    });
    fx
}

pub(super) fn landing() -> Fixture {
    entry_reads(2)
}

pub(super) fn pins_current(n: u64, merge: &str) -> Fixture {
    let fx = Fixture::new(&["hgl-project", "hgl-compiler"]);
    let main = "c".repeat(40);
    fx.api.set(|r| {
        r.main = main.clone();
        let p = r.pull(n, &"d".repeat(40));
        p.merged = Some(merge.into());
        p.branch = Some("codex/pins-compiler-cccccccc".into());
        r.gitlink(&main, "hgl-compiler", &main);
        r.gitlink(&main, "hgl_spec", &"5".repeat(40));
        r.gitlink(&main, "hgl_core", &"6".repeat(40));
    });
    let mut compiler = fx.api.repo(&fx.s.full("hgl-compiler"));
    compiler.main = main.clone();
    compiler.pull(7, HEAD).merged = Some(MERGE.into());
    compiler.commit(&main, MERGE);
    compiler.commit(MERGE, HEAD);
    compiler.parents.remove(HEAD);
    compiler.gitlink(&main, "spec/hgl_spec", &"5".repeat(40));
    compiler.gitlink(&main, "spec/hgl_core", &"6".repeat(40));
    drop(compiler);
    fx
}

/// A second sync completes the pin landing just before the selected read.
pub(super) fn race_pin(fx: &Fixture, bus: Bus, merge: &str, route: &str, n: u64) {
    let line = format!("20261128T000000Z hgl-project #{n} {merge}");
    fx.api.on(
        Method::Get,
        route,
        1,
        Hook::BeforeAsync(Box::pin(async move {
            store::append_bounded(&bus, state::KEY_LANDED, &line, 100)
                .await
                .unwrap();
            crate::progress::delete_for_test(&bus, "hgl-project", n)
                .await
                .unwrap();
        })),
    );
}

#[tokio::test]
async fn landing_and_train_fixtures_expose_the_expected_revisions() {
    let fx = landing();
    fx.run(async {
        for merged in [false, false, true] {
            let pr = crate::gate::fetch_pr(&fx.gh, &fx.s, "alpha", 7)
                .await
                .unwrap();
            assert_eq!(pr.merged, merged);
        }
    })
    .await;
    let fx = Fixture::new(&["alpha"]);
    fx.api.set(|r| auto_land(r, 7, HEAD, &"a".repeat(40)));
    assert_eq!(
        fx.run(crate::tier::auto_land_block(
            &fx.gh, &fx.s, "alpha", 7, HEAD, None, None
        ))
        .await
        .unwrap(),
        None
    );
}

async fn land_at_gate(fx: &Fixture, head: &str) -> crate::gate::Outcome {
    fx.run(async {
        let pr = crate::gate::fetch_pr(&fx.gh, &fx.s, "alpha", 7)
            .await
            .unwrap();
        assert_eq!(pr.head, head);
        Box::pin(crate::gate::evaluate(
            &fx.gh,
            &fx.s,
            None,
            "alpha",
            7,
            head,
            pr,
            &Default::default(),
            true,
            None,
            None,
        ))
        .await
        .unwrap()
    })
    .await
}

#[tokio::test]
async fn gate_rejects_another_merged_head_after_the_forge_confirmed_the_mark() {
    let (mut fx, repos) = mergeable();
    fx.s = without_receipts(fx.s, &["alpha"]);
    let head = repos.head(7);
    let other = repos.head(8);
    let api = std::sync::Arc::downgrade(&fx.api);
    fx.api.on(
        Method::Post,
        "pulls/7/merge",
        1,
        Hook::After(Box::new(move |reply| {
            assert_eq!(reply.status, 200);
            let api = api.upgrade().unwrap();
            let reads = api
                .calls()
                .iter()
                .filter(|c| c.method == Method::Get && c.path.ends_with("/pulls/7"))
                .count();
            // The provider confirms the mark on the next read. Only the gate sees the new head.
            api.edit_reply("pulls/7", reads + 2, move |pr| {
                assert_eq!(pr["merged"], true);
                assert!(pr["merge_commit_sha"].is_string());
                pr["head"]["sha"] = other.into();
            });
            Ok(reply)
        })),
    );
    let result = land_at_gate(&fx, &head).await;
    assert_eq!(fx.api.merged(7), Some(repos.main()));
    assert_eq!(result.kind(), crate::gate::Kind::Blocked, "{}", result.line);
    assert!(
        result
            .line
            .contains(&format!("merged at {} into main", &repos.head(8)[..8])),
        "{}",
        result.line
    );
    assert!(result.landed_merge().is_none() && result.merge_commit().is_none());
}

#[tokio::test]
async fn gate_lands_one_exact_head_through_the_two_bare_repositories() {
    let (mut fx, repos) = mergeable();
    fx.s = without_receipts(fx.s, &["alpha"]);
    let head = repos.head(7);
    let result = land_at_gate(&fx, &head).await;
    assert_eq!(result.kind(), crate::gate::Kind::Merged, "{}", result.line);
    let merge = repos.main();
    assert_eq!(result.merge_commit(), Some(merge.as_str()));
    assert_eq!(
        repos.parents(&repos.forge, &merge),
        [repos.base.clone(), head.clone()]
    );
    assert_eq!(merge, repos.mirror_main());
    let pr: serde_json::Value = serde_json::from_str(&fx.get("pulls/7").await.body).unwrap();
    assert_eq!(pr["merge_commit_sha"], merge);
    assert_eq!(pr["head"]["sha"], head);
    assert_eq!(pr["merge_base"], repos.base);
    assert_eq!(pr["base"]["sha"], repos.base);
    assert_eq!(pr["changed_files"], 1);
    assert_eq!(pr["additions"], 1);
    assert_eq!(pr["deletions"], 0);
    let diff = crate::testutil::forgejo::git::git(&repos.forge, &["diff", &repos.base, &head]);
    assert_eq!(fx.get("pulls/7.diff").await.body, format!("{diff}\n"));
    let calls = fx.api.calls();
    let writes = calls
        .iter()
        .filter(|c| c.method != Method::Get)
        .collect::<Vec<_>>();
    let [mark] = writes.as_slice() else {
        panic!("{writes:?}")
    };
    assert_eq!(mark.method, Method::Post);
    assert!(mark.path.ends_with("/pulls/7/merge"));
    let body = mark.body.as_ref().unwrap();
    assert_eq!(body["Do"], "manually-merged");
    assert_eq!(body["MergeCommitID"], merge);
}

#[tokio::test]
async fn racing_sync_finishes_at_the_pin_read() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let fx = pins_current(50, MERGE);
    let p = crate::progress::Progress::recorded(&"d".repeat(40), Some(MERGE));
    crate::progress::put_for_test(&b, "hgl-project", 50, &p)
        .await
        .unwrap();
    race_pin(&fx, bus(&h).await, MERGE, "pulls/50", 50);
    let result = fx
        .run(Box::pin(crate::pins::sync(
            &fx.gh,
            &fx.s,
            Some(&b),
            &crate::pins::PinOpts::default(),
            false,
        )))
        .await
        .unwrap();
    assert!(
        matches!(&result,crate::pins::Synced::Current(l) if l=="pins current at cccccccc"),
        "{result:?}"
    );
    assert!(
        !crate::progress::record_exists(&b, "hgl-project", 50)
            .await
            .unwrap()
    );
    assert_eq!(
        b.state_get(state::KEY_LANDED)
            .await
            .unwrap()
            .unwrap()
            .value
            .lines()
            .count(),
        1
    );
}
