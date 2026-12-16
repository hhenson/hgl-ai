use hgl_ai_proto::timer::{SCHEDULE_FLEET_HEALTH, SCHEDULE_FORGE_DOCTOR, SCHEDULE_RELEASE_BACK};
use hgl_ai_proto::{EventKind, FORGE_BACKUP_SCHEDULE, STREAM_EVENTS, responder_consumer};

use super::{Access, Row, Target, row, subj};

/// Reading and publishing `HGL_EVENTS` (hgl-ai#1006, hub.md's events table): one publish
/// row per kind per hub role. The rows bind once the hub's per-role accounts are cut
/// over (#147); E2's producers publish beside their notes (#1007). `tick` is
/// published by the scheduler (S1, hgl-ai#1018). The lander publishes `merged` until the
/// forge adaptor (A1) takes over. Both can publish the same merge fact during cutover.
pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    // A row for the one role at `index`, on the kind's one subject; `row` keeps the
    // lander and controller on the seat column (its index 0) and the bridge out.
    let one = |index: usize, kind: EventKind| {
        let mut access = [No; 9];
        access[index] = W;
        row(subj(kind.subject()), access)
    };
    // The provisioned durables (hub.md §6): pull from and acknowledge the one durable
    // per responder, each role its own only; the admin provisions them, so the rows
    // grant no create. The forge adaptor's, the usage service's, the notifier's and
    // the state projector's durables wait for their roles (A1, U2, S3, A2).
    let pull = |responder: &str| Target::ProvisionedFeed {
        stream: STREAM_EVENTS.into(),
        consumer: responder_consumer(responder),
    };
    let pull_one = |index: usize, responder: &str| {
        let mut access = [No; 9];
        access[index] = R;
        row(pull(responder), access)
    };
    let forge_event = |kind: EventKind| Row {
        forge_adaptor: W,
        ..row(subj(kind.subject()), [No; 9])
    };
    vec![
        Row {
            forge_backup: R,
            ..row(Target::AccountInfo, [No; 9])
        },
        Row {
            forge_backup: R,
            ..row(pull(FORGE_BACKUP_SCHEDULE), [No; 9])
        },
        Row {
            forge_backup: R,
            ..row(pull(SCHEDULE_FORGE_DOCTOR), [No; 9])
        },
        // Reading is by sequence only (`hgl-ai event tail`): no consumer, no ack.
        row(
            Target::BySequence(STREAM_EVENTS.into()),
            [R, R, R, R, No, No, No, No, No],
        ),
        // A seat (or a seat's run) publishes: the implementor's ready, the reviewer's
        // receipt, a blocked or a question, a run that failed, hit a soft limit or spent
        // its allowance, every run and a host's usage, and triage's escaped defect
        // (design/components/review.md). The lander and the controller keep the seat
        // column's rights; coordinators and builders also ask owner questions and report
        // host usage, and a coordinator publishes a displaced build's not-run.
        one(0, EventKind::Ready),
        one(0, EventKind::Receipt),
        one(0, EventKind::Blocked),
        row(
            subj(EventKind::Question.subject()),
            [W, W, W, No, No, No, No, No, No],
        ),
        one(0, EventKind::Failed),
        one(0, EventKind::SoftLimit),
        one(0, EventKind::AllowanceSpent),
        one(0, EventKind::Run),
        row(
            subj(EventKind::Usage.subject()),
            [W, W, W, No, No, No, No, No, No],
        ),
        one(0, EventKind::Escaped),
        // Only a builder publishes a verdict (BUILD-15); the coordinator may publish
        // the not-run of a build whose sleeping builder expired (design/components/builder.md).
        one(2, EventKind::Verdict),
        row(
            subj(EventKind::NotRun.subject()),
            [No, W, W, No, No, No, No, No, No],
        ),
        // The watcher's stall and the coordinator's routing decisions
        // (design/components/coordinator.md).
        one(1, EventKind::Stall),
        one(1, EventKind::DecisionRouting),
        // The lander's one gate answer (design/components/landing.md §4); the
        // controller's own decisions; the owner's decisions, the console's words only
        // (OWN-5) — the operator's come through it or the admin.
        Row {
            lander: W,
            ..row(subj(EventKind::Gate.subject()), [No; 9])
        },
        forge_event(EventKind::Issue),
        forge_event(EventKind::Comment),
        forge_event(EventKind::Review),
        forge_event(EventKind::Push),
        forge_event(EventKind::PullRequest),
        Row {
            lander: W,
            ..forge_event(EventKind::Merged)
        },
        Row {
            controller: W,
            ..row(subj(EventKind::DecisionController.subject()), [No; 9])
        },
        one(3, EventKind::DecisionOwner),
        // Only the scheduler publishes `tick` events (design/components/scheduler.md, hgl-ai#1018).
        Row {
            scheduler: W,
            ..row(subj(EventKind::Tick.subject()), [No; 9])
        },
        // The coordinator's and the watcher's feeds are the coordinator's; the
        // console's own; the controller's own; the lander's the post-merge responders
        // (design/components/landing.md) and the release-back watcher.
        pull_one(1, "coordinator"),
        pull_one(1, "watcher"),
        // The coordinator's own fleet-health tick durable (hgl-ai#1423).
        pull_one(1, SCHEDULE_FLEET_HEALTH),
        pull_one(1, hgl_ai_proto::timer::SCHEDULE_NIGHTLY),
        pull_one(1, hgl_ai_proto::timer::SCHEDULE_GATE_SPEED),
        pull_one(3, "console"),
        Row {
            controller: R,
            ..row(pull("controller"), [No; 9])
        },
        Row {
            lander: R,
            ..row(pull("pin-updater"), [No; 9])
        },
        Row {
            lander: R,
            ..row(pull("recipe-refresher"), [No; 9])
        },
        Row {
            lander: R,
            ..row(pull(SCHEDULE_RELEASE_BACK), [No; 9])
        },
    ]
}
