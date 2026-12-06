use hgl_ai_bus::timers::{KV_TIMERS, TIMER_GENERATOR_LEASE};
use hgl_ai_proto::{KV_LOCKS, KV_STATE, SCHEDULE_STATE_KEYS};

use super::{Access, Row, Target, keys, kv, row};

/// The scheduler service's hub access (hgl-ai#786, hgl-ai#1018):
/// - `Role::Scheduler` holds `HGL_LOCKS/timer.generator`, reads/lists/writes `HGL_TIMERS`
///   without creating consumers, reads `HGL_STATE/schedule.>` without writing `HGL_STATE`,
///   and publishes `hgl.events.tick` (in `access_events.rs`).
/// - Only the controller and the owner (console) write dynamic schedules and manual trigger
///   requests (`HGL_STATE/schedule.>`).
/// - Seats, the coordinator (watcher), builders, the lander, the controller and the console
///   read `HGL_TIMERS` (`st.>` and `hb`) without consumers.
pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, RW};
    // Columns: seat, coord, builder, console, slack, screen, screen-rules, precheck-rules, precheck.
    vec![
        // AccountInfo so `Bus::connect` probes the hub cleanly on role accounts.
        Row {
            scheduler: R,
            ..row(Target::AccountInfo, [No; 9])
        },
        // `HGL_TIMERS`: scheduler reads, lists and writes whole bucket (no consumers).
        Row {
            scheduler: RW,
            ..row(
                Target::DirectKeys {
                    bucket: KV_TIMERS.into(),
                    keys: ">".into(),
                },
                [No; 9],
            )
        },
        // Readers of schedule state (`schedule list`, console tab, watcher, doctor):
        // list keys via STREAM.INFO and direct-get `st.>` and `hb`; no write, no consumer.
        row(
            Target::StreamInfo(kv(KV_TIMERS)),
            [R, R, R, R, No, No, No, No, No],
        ),
        row(keys(KV_TIMERS, "st.>"), [R, R, R, R, No, No, No, No, No]),
        row(keys(KV_TIMERS, "hb"), [R, R, R, R, No, No, No, No, No]),
        // `HGL_LOCKS`: scheduler holds only its own exclusivity lease (`timer.generator`).
        Row {
            scheduler: R,
            ..row(Target::StreamInfo(kv(KV_LOCKS)), [No; 9])
        },
        Row {
            scheduler: RW,
            ..row(keys(KV_LOCKS, TIMER_GENERATOR_LEASE), [No; 9])
        },
        // `HGL_STATE/schedule.>`: controller and owner (console) write dynamic schedule
        // definitions and manual trigger requests; scheduler reads them without writing
        // `HGL_STATE`; other roles read only (denied write by `WRITE_NARROWED`).
        Row {
            scheduler: R,
            ..row(Target::StreamInfo(kv(KV_STATE)), [No; 9])
        },
        Row {
            controller: RW,
            scheduler: R,
            ..row(
                keys(KV_STATE, SCHEDULE_STATE_KEYS),
                [R, R, R, RW, No, No, No, No, No],
            )
        },
    ]
}
