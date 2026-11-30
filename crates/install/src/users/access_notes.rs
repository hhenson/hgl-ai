use hgl_ai_proto::{OWNER_NOTES_PREFIX, SCREEN_NOTES_PREFIX, STREAM_NOTES, SUBJECT_PREFIX, Seat};

use super::{Access, Row, Target, row, subj};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![
        row(Target::AccountInfo, [R, R, R, R, R, R, No, No, No]),
        row(
            subj(format!("{}.>", hgl_ai_proto::ROUTING_PREFIX)),
            [No, W, No, No, No, No, No, No, No],
        ),
        row(
            Target::Stream(hgl_ai_proto::STREAM_ROUTING.into()),
            [R, R, R, R, No, No, No, No, No],
        ),
        // Notes: seats, the coordinator and builders send them; the console its `tick`.
        row(
            subj(format!("{SUBJECT_PREFIX}.*")),
            [W, W, W, W, No, No, No, No, No],
        ),
        row(
            subj(format!("{OWNER_NOTES_PREFIX}.*")),
            [No, No, No, W, No, No, No, No, No],
        ),
        row(
            Target::Stream(STREAM_NOTES.into()),
            [R, R, R, R, No, No, No, No, No],
        ),
        row(
            subj(format!("{SCREEN_NOTES_PREFIX}.*")),
            [No, No, No, No, No, W, No, No, No],
        ),
        row(
            Target::ProvisionedFeed {
                stream: STREAM_NOTES.into(),
                consumer: Seat::screen().consumer(),
            },
            [No, No, No, No, No, R, No, No, No],
        ),
    ]
}
