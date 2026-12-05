use hgl_ai_proto::STREAM_EVENTS;

use super::{Access, Row, Target, row};

/// Who may read `HGL_EVENTS` (hgl-ai#1006). Reading is by sequence only (`hgl-ai event
/// tail`): no consumer, no ack. The publish rows come with the producers (E2, #1007);
/// the rows bind once the hub's per-role accounts are cut over (#147).
pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![row(
        Target::BySequence(STREAM_EVENTS.into()),
        [R, R, R, R, No, No, No, No, No],
    )]
}
