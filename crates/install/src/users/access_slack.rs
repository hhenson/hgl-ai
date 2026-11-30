use hgl_ai_proto::KV_SLACK;

use super::{Access, Row, all, keys, row};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, RW};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![
        // The console reads the permalink index; delivery state is the adapter's.
        row(
            keys(KV_SLACK, "links.*.*"),
            [No, No, No, R, No, No, No, No, No],
        ),
        row(all(KV_SLACK), [No, No, No, No, RW, No, No, No, No]),
    ]
}
