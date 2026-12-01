use hgl_ai_proto::build::KV_BUILD;
use hgl_ai_proto::{KV_CONSOLE, KV_METRICS};

use super::{Access, Row, all, keys, row};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, RW, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![
        // Build runs and the repository configuration that builders and releases use.
        row(all(KV_BUILD), [R, R, R, R, No, No, No, No, No]),
        row(keys(KV_BUILD, "run.>"), [W, W, W, No, No, No, No, No, No]),
        Row {
            lander: W,
            ..row(keys(KV_BUILD, "recipe.>"), [No; 9])
        },
        Row {
            lander: W,
            ..row(keys(KV_BUILD, "release.>"), [No; 9])
        },
        row(all(KV_METRICS), [R, RW, R, R, No, No, No, No, No]),
        row(all(KV_CONSOLE), [No, No, No, RW, No, No, No, No, No]),
    ]
}
