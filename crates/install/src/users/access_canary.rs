use hgl_ai_proto::KV_CANARY;

use super::{Access, Row, Target, row};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![row(
        Target::Canary(KV_CANARY.into()),
        [R, R, R, R, R, No, No, No, No],
    )]
}
