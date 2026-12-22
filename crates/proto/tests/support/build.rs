//! Builder receipt inputs shared by the protocol, transport and delivery tests.
use hgl_ai_proto::Seat;
use hgl_ai_proto::build::{
    BUILD_VERSION, BuildJob, BuildStatus, Platform, Summary, Tests, reply_seat,
};
use std::collections::BTreeMap;

pub fn job(id: &str, repo: &str, requester: &str, notify: Option<&str>) -> BuildJob {
    BuildJob {
        measurement: false,
        worktree_trigger: None,
        at_ready: false,
        v: BUILD_VERSION,
        id: id.into(),
        repo: repo.into(),
        head: "a".repeat(40),
        base: Some("main".into()),
        train_base: Vec::new(),
        issue: 1383,
        steps: None,
        recipe_rev: Some(1),
        keep_going: false,
        cold: false,
        worktree: false,
        source: None,
        verdict: None,
        full: false,
        reply_to: reply_seat(id).unwrap(),
        notify: notify.map(|s| Seat::new(s).unwrap()),
        requester: requester.into(),
    }
}

pub fn summary(job: &BuildJob, host: &str, status: BuildStatus, wall_ms: u64) -> Summary {
    Summary {
        reused: None,
        builder_job: true,
        slot: None,
        worktree: job.worktree,
        reoffered_from: None,
        queued_ms: None,
        queue_position: None,
        attempt: None,
        previous_attempts: Vec::new(),
        source_head: None,
        checkout_sha: None,
        tree: None,
        v: BUILD_VERSION,
        id: job.id.clone(),
        repo: job.repo.clone(),
        head: Some(job.head.clone()),
        base: job.base.clone(),
        base_sha: None,
        base_tree: None,
        dirty: false,
        host: host.into(),
        platform: Platform::Linux,
        executor: "local".into(),
        proxy: None,
        requester: Some(job.requester.clone()),
        issue: None,
        status,
        reason: None,
        not_run_cause: None,
        recipe_rev: job.recipe_rev,
        started_at: "20261207T120000Z".into(),
        ended_at: Some("20261207T120100Z".into()),
        wall_ms,
        log_dir: "logs".into(),
        steps: vec![],
        total_steps: None,
        errors: vec![],
        errors_total: 0,
        tests: Tests::default(),
        warnings_total: 0,
        warnings: BTreeMap::new(),
        admission: None,
    }
}
