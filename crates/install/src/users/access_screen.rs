use hgl_ai_proto::{KV_PRECHECK, KV_SCREEN, SCREEN_LOG_KEYS, SCREEN_RULE_KEYS};

use super::{Access, Row, Target, keys, kv, row};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, RW, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules.
    vec![
        row(
            keys(KV_SCREEN, SCREEN_RULE_KEYS),
            [No, No, No, No, No, R, RW, No],
        ),
        row(
            keys(KV_SCREEN, SCREEN_LOG_KEYS),
            [No, No, No, No, No, W, R, No],
        ),
        row(keys(KV_PRECHECK, "rules"), [R, R, R, No, No, R, No, RW]),
        row(
            keys(KV_PRECHECK, "counter.>"),
            [R, RW, R, No, No, R, No, No],
        ),
        row(
            Target::StreamInfo(kv(KV_SCREEN)),
            [No, No, No, No, No, No, R, No],
        ),
    ]
}
