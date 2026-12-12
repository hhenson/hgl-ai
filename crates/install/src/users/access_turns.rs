use hgl_ai_proto::STREAM_TURNS;
use hgl_ai_proto::turns::TURNS_PREFIX;

use super::{Access, Row, Target, row, subj};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    // The console, the controller and the operator (the coordinator's user) read them
    // (hgl-ai#1861: `backtest archive`); the telemetry viewer gains nothing.
    let mut records = row(
        Target::Stream(STREAM_TURNS.into()),
        [No, R, No, R, No, No, No, No, No],
    );
    records.controller = R;
    vec![
        // Bridges publish one immutable record per completed turn (hgl-ai#728).
        row(
            subj(format!("{TURNS_PREFIX}.>")),
            [W, No, No, No, No, No, No, No, No],
        ),
        records,
    ]
}
