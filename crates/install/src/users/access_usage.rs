use hgl_ai_proto::{KV_USAGE, STREAM_USAGE, USAGE_PREFIX};

use super::{Access, Row, Target, all, row, subj};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, RW, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![
        // Usage records and their history (PROTO-23, PROTO-24).
        row(all(KV_USAGE), [RW, RW, RW, R, No, No, No, No, No]),
        row(
            subj(format!("{USAGE_PREFIX}.>")),
            [W, W, W, No, No, No, No, No, No],
        ),
        row(
            Target::Stream(STREAM_USAGE.into()),
            [R, R, R, R, No, No, No, No, No],
        ),
    ]
}
