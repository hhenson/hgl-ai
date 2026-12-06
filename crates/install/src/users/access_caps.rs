use hgl_ai_proto::KV_CAPS;

use super::{Access, Row, all, row};

/// The capability table (hgl-ai#1069): every role reads it; only the controller's
/// and the owner's (the console's) credentials write it. The row's reads include the
/// whole-bucket listing `fleet capability list` needs (`STREAM.INFO` with the subject
/// filter), so a seat, the coordinator and the lander can all see the grid.
pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, RW};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![Row {
        controller: RW,
        ..row(all(KV_CAPS), [R, R, R, RW, No, R, No, No, No])
    }]
}
