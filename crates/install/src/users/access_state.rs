use hgl_ai_proto::build::KV_VERDICTS;
use hgl_ai_proto::{
    INBOX_RELEASE_KEYS, KEY_DECISIONS, KEY_FORGE_FINDINGS, KEY_FORGE_FIXES, KV_ENDED, KV_HOSTS,
    KV_LOCKS, KV_STATE, KV_THREADS, KV_TREES, SEQUENCE_STATE_KEYS, SLACK_STATUS_FEED, STREAM_OWNER,
};

use hgl_ai_proto::review_policy;
use hgl_ai_proto::runbook::KEY as RUNBOOK_KEY;

// `RUNBOOK_KEY`, `review_policy` and `INBOX_RELEASE_KEYS` rows are listed in `accounts::WRITE_NARROWED`,
// which the accounts layout denies.

use super::{Access, Row, Target, all, keys, kv, row};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, RW, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![
        row(all(KV_THREADS), [R, R, R, RW, No, No, No, No, No]),
        // `rule act` reads one thread to check the owner's answer (hgl-ai#1763): a get by
        // key, with no listing or watch.
        row(keys(KV_THREADS, "*"), [No, No, No, No, No, No, R, No, No]),
        row(all(KV_STATE), [RW, RW, RW, R, No, R, No, No, No]),
        Row {
            lander: RW,
            ..row(
                keys(KV_STATE, hgl_ai_proto::LANDER_KEYS),
                [R, R, R, R, No, R, No, No, No],
            )
        },
        Row {
            forge_backup: RW,
            ..row(keys(KV_STATE, KEY_FORGE_FIXES), [No; 9])
        },
        Row {
            forge_backup: R,
            ..row(Target::StreamInfo(kv(KV_STATE)), [No; 9])
        },
        Row {
            controller: RW,
            ..row(
                // The coordinator's responder claims and records starts (hgl-ai#1466).
                keys(KV_STATE, SEQUENCE_STATE_KEYS),
                [R, RW, R, RW, No, R, No, No, No],
            )
        },
        Row {
            controller: RW,
            ..row(
                keys(KV_STATE, hgl_ai_proto::usage_dispatch::KEY),
                [R, R, R, RW, No, R, No, No, No],
            )
        },
        row(
            keys(KV_STATE, hgl_ai_proto::capacity::KEY),
            [R, RW, R, R, No, R, No, No, No],
        ),
        // The operator inbox snapshot suppresses owner pages (hgl-ai#2110).
        row(
            keys(KV_STATE, hgl_ai_proto::KEY_COORD_OPERATOR),
            [R, RW, R, R, No, R, No, No, No],
        ),
        row(
            keys(KV_STATE, hgl_ai_proto::KEY_COORD_TASK_HEADS),
            [R, RW, R, R, No, R, No, No, No],
        ),
        // The coordinator's answers to a seat's gate asks (hgl-ai#2471): a seat reads its
        // own and asks on `gate.ask.>`, which it writes with the rest of the bucket.
        row(
            keys(KV_STATE, hgl_ai_proto::GATE_ANSWER_KEYS),
            [R, RW, R, R, No, R, No, No, No],
        ),
        row(
            keys(KV_STATE, hgl_ai_proto::GATE_SPEED_KEYS),
            [R, RW, R, R, No, R, No, No, No],
        ),
        row(
            keys(KV_STATE, hgl_ai_proto::GATE_SPEED_CONSOLE),
            [R, R, R, RW, No, R, No, No, No],
        ),
        row(
            keys(KV_STATE, hgl_ai_proto::OWNER_LAND_KEYS),
            [R, R, R, RW, No, R, No, No, No],
        ),
        row(
            keys(KV_STATE, "idle-intake.>"),
            [R, RW, R, R, No, R, No, No, No],
        ),
        Row {
            controller: RW,
            ..row(
                keys(KV_STATE, "idle-intake-ack.>"),
                [R, R, R, R, No, R, No, No, No],
            )
        },
        row(
            keys(KV_STATE, "authors.>"),
            [R, RW, R, R, No, R, No, No, No],
        ),
        // The controller's runbook and its history (hgl-ai#721): instructions every
        // headless controller turn follows, so only the lander publishes them.
        Row {
            lander: RW,
            ..row(keys(KV_STATE, RUNBOOK_KEY), [R, R, R, R, No, R, No, No, No])
        },
        Row {
            lander: RW,
            ..row(
                keys(KV_STATE, &format!("{RUNBOOK_KEY}.>")),
                [R, R, R, R, No, R, No, No, No],
            )
        },
        // The review policy and its history (hgl-ai#2526): which receipts let a change
        // land, so only the runbook's writer, the lander, writes them.
        Row {
            lander: RW,
            ..row(
                keys(KV_STATE, review_policy::KEY),
                [R, R, R, R, No, R, No, No, No],
            )
        },
        Row {
            lander: RW,
            ..row(
                keys(KV_STATE, review_policy::KEYS),
                [R, R, R, R, No, R, No, No, No],
            )
        },
        // The forge providers' finding records (FORGE-5): opened when a thread is first seen
        // and closed by `thread resolve`, which checks the opener, owner or controller rule:
        // only the roles that run it (the controller, the lander, the coordinator) write them.
        // A seat, a builder, the console and the screen read them, as they read the bucket.
        Row {
            controller: RW,
            lander: RW,
            ..row(
                keys(KV_STATE, &format!("{KEY_FORGE_FINDINGS}.>")),
                [R, RW, R, R, No, R, No, No, No],
            )
        },
        // Durable release decisions and pending notices for headless controller seats
        // (hgl-ai#764): only the controller-bridge role may read and write them.
        Row {
            controller_bridge: RW,
            ..row(keys(KV_STATE, INBOX_RELEASE_KEYS), [No; 9])
        },
        row(
            keys(KV_STATE, KEY_DECISIONS),
            [No, No, No, W, No, No, RW, No, No],
        ),
        row(
            Target::Feed {
                stream: STREAM_OWNER.into(),
                consumer: SLACK_STATUS_FEED.into(),
            },
            [No, No, No, No, R, No, No, No, No],
        ),
        row(
            keys(KV_STATE, hgl_ai_proto::SLACK_STARTUP_KEY),
            [No, No, No, No, W, No, No, No, No],
        ),
        row(
            Target::StreamInfo(kv(KV_STATE)),
            [No, No, No, No, R, No, No, No, No],
        ),
        // The local build verdicts the merge gate reads (BUILD-15).
        row(all(KV_VERDICTS), [R, R, RW, R, No, No, No, No, No]),
        row(all(KV_HOSTS), [RW, RW, RW, R, No, No, No, No, No]),
        row(all(KV_TREES), [RW, RW, RW, R, No, R, No, No, No]),
        row(all(KV_LOCKS), [RW, RW, RW, R, No, No, No, No, No]),
        row(
            keys(KV_LOCKS, hgl_ai_proto::SEQUENCE_LEASE_KEYS),
            [No, No, No, W, No, No, No, No, No],
        ),
        row(all(KV_ENDED), [RW, RW, RW, R, No, No, No, No, No]),
    ]
}
