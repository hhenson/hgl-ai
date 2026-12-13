use super::*;
use hgl_ai_proto::build::{StepSummary, TriggerSkip};
use std::sync::Mutex;

const COMMIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const RECIPE: &str = r#"
repo = "demo"
[[step]]
name = "test"
paths = ["src/**"]
run = "true"
[[step]]
name = "package"
platforms = ["linux"]
on = ["release"]
run = "true"
"#;

fn requests(repo: &str, commit: &str) -> Requests {
    Requests {
        repo: repo.into(),
        commit: commit.into(),
        revision: 73,
        stream: "fixture".into(),
        from: 1,
        linux: Request {
            id: "20261213-080000-000001".into(),
            builder: "builder1".into(),
        },
        macos: Request {
            id: "20261213-080000-000002".into(),
            builder: "builder2".into(),
        },
    }
}

impl Fleet for Mutex<Verdict> {
    fn plan<'a>(&'a self, repo: &'a str, commit: &'a str) -> BoxFuture<'a, Result<Requests>> {
        Box::pin(async move { Ok(requests(repo, commit)) })
    }

    fn check<'a>(
        &'a self,
        requests: &'a Requests,
        repo: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Verdict>> {
        assert_eq!((&*requests.repo, &*requests.commit), (repo, commit));
        Box::pin(async { Ok(self.lock().unwrap().clone()) })
    }
}

fn pass(platform: Platform, req: &Request) -> Summary {
    let mut s: Summary = serde_json::from_value(serde_json::json!({
        "v":BUILD_VERSION, "id":req.id, "repo":"demo", "host":req.builder,
        "head":COMMIT, "checkout_sha":COMMIT, "platform":platform, "executor":"local",
        "requester":"release", "builder_job":true,"status":"pass","recipe_rev":73,
        "started_at":"20261213T080000Z","ended_at":"20261213T080001Z","log_dir":"","steps":[],
        "tests":{"passed":1,"skipped":0,"failed":0}
    }))
    .unwrap();
    let mut test = StepSummary::new("test", StepStatus::Pass);
    test.selection = Some(StepSelection::ReleaseTag);
    test.index = Some(1);
    test.exit = Some(0);
    s.steps.push(test);
    if platform == Platform::Linux {
        let mut pack = StepSummary::new("package", StepStatus::Pass);
        pack.index = Some(2);
        pack.exit = Some(0);
        s.steps.push(pack);
    }
    s.total_steps = Some(s.steps.len() as u32);
    s
}

#[test]
fn only_two_complete_matching_passes_release() {
    let plan = requests("demo", COMMIT);
    let recipe = Recipe::parse(RECIPE).unwrap();
    let linux = pass(Platform::Linux, &plan.linux);
    let macos = pass(Platform::Macos, &plan.macos);
    let judge = |a, b| plan.judge(&recipe, a, b);
    assert_eq!(judge(Some(&linux), Some(&macos)), Verdict::Passed);
    for (a, b) in [(None, None), (Some(&linux), None), (None, Some(&macos))] {
        assert!(matches!(judge(a, b), Verdict::Pending(_)));
    }
    let mut failed = macos.clone();
    failed.status = BuildStatus::Fail;
    assert!(matches!(
        judge(Some(&linux), Some(&failed)),
        Verdict::Failed(_)
    ));
    assert!(matches!(judge(None, Some(&failed)), Verdict::Failed(_)));
    let mut changed = plan.clone();
    changed.commit = "c".repeat(40);
    assert!(matches!(
        changed.judge(&recipe, Some(&linux), Some(&macos)),
        Verdict::Failed(_)
    ));
    let reject = |edit: fn(&mut Summary)| {
        let mut wrong = linux.clone();
        edit(&mut wrong);
        assert!(matches!(
            plan.judge(&recipe, Some(&wrong), Some(&macos)),
            Verdict::Failed(_)
        ));
    };
    reject(|s| s.id = "20261213-080000-000003".into());
    reject(|s| s.platform = Platform::Macos);
    reject(|s| s.repo = "another".into());
    reject(|s| s.host = "different".into());
    reject(|s| s.recipe_rev = Some(72));
    reject(|s| s.checkout_sha = Some("a".repeat(40)));
    reject(|s| s.issue = Some(4));
    reject(|s| s.worktree = true);
    reject(|s| s.total_steps = None);
    reject(|s| {
        s.steps.pop();
        s.total_steps = Some(1);
    });
    reject(|s| s.steps[1].name = "test".into());
    reject(|s| s.steps[1].status = StepStatus::Skipped);
    reject(|s| s.steps[1].status = StepStatus::NotRun);
    reject(|s| s.steps[1].trigger_skip = Some(TriggerSkip::MainOnly));
    reject(|s| s.steps[0].selection = Some(StepSelection::Full));
    reject(|s| s.steps[0].changed_paths = Some(1));
}
