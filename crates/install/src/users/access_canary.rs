use super::*;

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules.
    vec![row(
        Target::Canary(KV_CANARY.into()),
        [R, R, R, R, R, No, No, No],
    )]
}
