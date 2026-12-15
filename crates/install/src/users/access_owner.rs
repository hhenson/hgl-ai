use hgl_ai_proto::{
    CONSOLE_PREFIX, OWNER_PREFIX, SLACK_DIGEST_PREFIX, SLACK_FEED, SLACK_OWNER_FILTER, STREAM_OWNER,
};

use super::{Access, CONSOLE_FEED, Row, Target, row, subj};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![
        // Agents to the owner; the owner's thread events (Slack only its own).
        row(
            subj(format!("{CONSOLE_PREFIX}.>")),
            [W, W, W, No, No, No, No, No, No],
        ),
        row(
            subj(hgl_ai_proto::GATE_SPEED_PAGE.into()),
            [No, W, No, No, No, No, No, No, No],
        ),
        row(
            subj(format!("{OWNER_PREFIX}.thread.*")),
            [No, No, No, W, No, No, No, No, No],
        ),
        row(
            subj(SLACK_OWNER_FILTER.into()),
            [No, No, No, No, W, No, No, No, No],
        ),
        row(
            subj(format!("{SLACK_DIGEST_PREFIX}.*.*")),
            [No, No, No, W, No, No, No, No, No],
        ),
        row(
            Target::BySequence(STREAM_OWNER.into()),
            [R, R, R, R, R, No, No, No, No],
        ),
        row(
            Target::Feed {
                stream: STREAM_OWNER.into(),
                consumer: CONSOLE_FEED.into(),
            },
            [No, No, No, R, No, No, No, No, No],
        ),
        row(
            Target::ProvisionedFeed {
                stream: STREAM_OWNER.into(),
                consumer: hgl_ai_proto::GATE_SPEED_FEED.into(),
            },
            [No, No, No, R, No, No, No, No, No],
        ),
        row(
            Target::Feed {
                stream: STREAM_OWNER.into(),
                consumer: SLACK_FEED.into(),
            },
            [No, No, No, No, R, No, No, No, No],
        ),
    ]
}
