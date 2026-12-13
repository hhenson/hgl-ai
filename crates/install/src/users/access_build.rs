use hgl_ai_proto::build::{COMPLETION_KEYS, KV_BUILD};
use hgl_ai_proto::{KV_CONSOLE, KV_METRICS};

use super::{Access, Row, Target, all, keys, kv, row};

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, RW, W};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![
        // Build runs and the repository configuration that builders and releases use.
        row(all(KV_BUILD), [R, R, R, R, No, No, No, No, No]),
        row(
            keys(KV_BUILD, "nightly.>"),
            [No, W, No, No, No, No, No, No, No],
        ),
        // Every landing lock holder must fence a prior release writer.
        row(
            keys(KV_BUILD, "landing.>"),
            [W, W, W, No, No, No, No, No, No],
        ),
        row(keys(KV_BUILD, "run.>"), [W, W, W, No, No, No, No, No, No]),
        // Durable builder completion evidence (hgl-ai#1362): only builders write it;
        // existing bucket readers keep read access through `all(KV_BUILD)`.
        row(
            keys(KV_BUILD, COMPLETION_KEYS),
            [No, No, W, No, No, No, No, No, No],
        ),
        Row {
            lander: W,
            ..row(keys(KV_BUILD, "recipe.>"), [No; 9])
        },
        // Review recipes are stored under their own key and never replace the active gate
        // recipe (`recipe.>`), so the lander and the controller may import them (hgl-ai#866).
        Row {
            lander: W,
            controller: W,
            review_recipe: W,
            ..row(keys(KV_BUILD, "review-recipe.>"), [No; 9])
        },
        Row {
            review_recipe: R,
            ..row(Target::AccountInfo, [No; 9])
        },
        Row {
            review_recipe: R,
            ..row(Target::StreamInfo(kv(KV_BUILD)), [No; 9])
        },
        Row {
            lander: W,
            ..row(keys(KV_BUILD, "release.>"), [No; 9])
        },
        // Release-back's journal and epoch fence have their own namespaces.
        Row {
            lander: W,
            ..row(keys(KV_BUILD, "release-back.>"), [No; 9])
        },
        Row {
            lander: W,
            ..row(keys(KV_BUILD, "release-back-epoch.>"), [No; 9])
        },
        row(all(KV_METRICS), [R, RW, R, R, No, No, No, No, No]),
        row(all(KV_CONSOLE), [No, No, No, RW, No, No, No, No, No]),
    ]
}
