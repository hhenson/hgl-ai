use hgl_ai_proto::{
    KV_PRECHECK, KV_PRECHECK_REQUESTS, KV_PRECHECK_RUNS, KV_SCREEN, SCREEN_LOG_COUNTER,
    SCREEN_LOG_KEYS, SCREEN_RULE_KEYS,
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
            [No, No, No, R, No, R, RW, No, No],
        ),
        row(
            keys(KV_SCREEN, SCREEN_LOG_KEYS),
            [No, No, No, No, No, RW, R, No, No],
        ),
        // The console counts the log by new records, never by key (hgl-ai#1786).
        row(
            Target::KeyPulls {
                bucket: KV_SCREEN.into(),
                keys: SCREEN_LOG_KEYS.into(),
                consumer: SCREEN_LOG_COUNTER.into(),
            },
            [No, No, No, R, No, No, No, No, No],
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
        // The console's stream info shows every key name of the bucket, intake key names
        // (a note's kind and sequence) included; it reads no intake value (hgl-ai#1786,
        // documented in docs/install-profiles.md).
        row(
            Target::StreamInfo(kv(KV_SCREEN)),
            [No, No, No, R, No, No, R, No, No],
        ),
    ]
}
