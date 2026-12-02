use hgl_ai_proto::{
    KV_PRECHECK, KV_PRECHECK_REQUESTS, KV_PRECHECK_RUNS, KV_SCREEN, SCREEN_LOG_KEYS,
    SCREEN_RULE_KEYS,
    precheck::{RUN_CLAIM_KEYS, RUN_REPLY_KEYS, RUN_REQUEST_KEYS},
};

use super::{Access, Row, Target, keys, kv, row};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, RW, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![
        row(
            keys(KV_SCREEN, "intake.>"),
            [W, W, W, No, No, No, R, No, No],
        ),
        row(
            keys(KV_SCREEN, SCREEN_RULE_KEYS),
            [No, No, No, No, No, R, RW, No, No],
        ),
        row(
            keys(KV_SCREEN, SCREEN_LOG_KEYS),
            [No, No, No, No, No, RW, R, No, No],
        ),
        row(keys(KV_PRECHECK, "rules"), [R, R, R, No, No, R, No, RW, No]),
        row(
            keys(KV_PRECHECK, "counter.>"),
            [R, RW, R, No, No, R, No, No, No],
        ),
        row(
            keys(KV_PRECHECK_REQUESTS, RUN_REQUEST_KEYS),
            [No, RW, No, No, No, No, No, No, R],
        ),
        row(
            keys(KV_PRECHECK_RUNS, RUN_CLAIM_KEYS),
            [No, No, No, No, No, No, No, No, W],
        ),
        row(
            keys(KV_PRECHECK_RUNS, RUN_REPLY_KEYS),
            [No, R, No, No, No, No, No, No, W],
        ),
        row(
            Target::StreamInfo(kv(KV_PRECHECK_REQUESTS)),
            [No, No, No, No, No, No, No, No, R],
        ),
        row(
            Target::StreamInfo(kv(KV_SCREEN)),
            [No, No, No, No, No, No, R, No, No],
        ),
    ]
}
