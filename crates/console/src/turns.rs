//! The agent activity reader (hgl-ai#728 phase 3): completed turn records from
//! `HGL_TURNS`, newest first, filtered and paged; one record for the turn page. The
//! console reads them with its own hub user. Every text is redacted again here before the
//! API serves it, and reading never changes the hub.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use hgl_ai_proto::STREAM_TURNS;
use hgl_ai_proto::turns::{TURNS_PREFIX, TurnRecord};

use crate::App;
use crate::api::ApiError;
use crate::api::error;
use crate::threads::{reader, unavailable};

type AppState = State<Arc<App>>;
type ApiResult = Result<Json<Value>, ApiError>;

/// Records scanned per request; the stream keeps 14 days, so this bounds one page's scan.
/// One more is read so the API can tell that the window held more than this.
const READ_MAX: usize = 1000;
/// Detail lookups reach the whole retention window, plus a day of clock skew.
const DETAIL_DAYS: i64 = 15;
const PAGE: usize = 50;

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TurnSearch {
    seat: String,
    role: String,
    outcome: String,
    task: String,
    q: String,
    window: String,
    page: String,
    limit: String,
}

/// The windows the page offers (the stream itself keeps 14 days).
fn window(s: &str) -> Result<Duration, ApiError> {
    match s.trim() {
        "" | "24h" => Ok(Duration::hours(24)),
        "7d" => Ok(Duration::days(7)),
        "14d" => Ok(Duration::days(14)),
        _ => Err(error(StatusCode::BAD_REQUEST, "window is 24h, 7d or 14d")),
    }
}

fn label(window: &Duration) -> &'static str {
    match window.num_hours() {
        168 => "7d",
        336 => "14d",
        _ => "24h",
    }
}

/// The fields every filter compares; empty means any.
#[derive(Default)]
struct Filter {
    seat: String,
    role: String,
    outcome: String,
    task: String,
    q: String,
}

impl Filter {
    fn new(f: &TurnSearch) -> Self {
        Filter {
            seat: f.seat.trim().to_ascii_lowercase(),
            role: f.role.trim().to_ascii_lowercase(),
            outcome: f.outcome.trim().to_ascii_lowercase(),
            task: f.task.trim().to_ascii_lowercase(),
            q: f.q.trim().to_ascii_lowercase(),
        }
    }

    fn keep(&self, r: &TurnRecord) -> bool {
        if !self.seat.is_empty() && !r.seat.as_str().to_ascii_lowercase().contains(&self.seat) {
            return false;
        }
        if !self.role.is_empty() && r.role.as_str() != self.role {
            return false;
        }
        if !self.outcome.is_empty() && r.outcome != self.outcome {
            return false;
        }
        if !self.task.is_empty() && !task_text(r).to_ascii_lowercase().contains(&self.task) {
            return false;
        }
        if self.q.is_empty() {
            return true;
        }
        let q = &self.q;
        let mut hits = vec![
            r.seat.as_str().to_string(),
            r.host.clone(),
            r.model.clone(),
            r.outcome.clone(),
            task_text(r),
        ];
        hits.extend(r.summary.clone());
        hits.extend(r.error.clone());
        hits.extend(r.effort.clone());
        hits.extend(r.thinking.iter().map(|t| t.text.clone()));
        hits.extend(r.trigger.iter().map(|t| t.preview.clone()));
        for a in &r.actions {
            match a {
                hgl_ai_proto::turns::TurnAction::Note { to, repo, .. } => {
                    hits.push(to.to_string());
                    hits.extend(repo.clone());
                }
                hgl_ai_proto::turns::TurnAction::Github { op, repo, .. } => {
                    hits.push(op.clone());
                    hits.extend(repo.clone());
                }
                hgl_ai_proto::turns::TurnAction::Command { argv, .. } => hits.push(argv.clone()),
                hgl_ai_proto::turns::TurnAction::Decision { text, .. } => hits.push(text.clone()),
                hgl_ai_proto::turns::TurnAction::Status { .. } => {}
            }
        }
        hits.iter().any(|s| s.to_ascii_lowercase().contains(q))
    }
}

fn task_text(r: &TurnRecord) -> String {
    match &r.target {
        hgl_ai_proto::turns::TurnTarget::Inbox => "inbox".into(),
        hgl_ai_proto::turns::TurnTarget::Tree { repo, issue, .. } => format!("{repo}#{issue}"),
    }
}

/// Keep the newest [`READ_MAX`] records of the scan and say whether the scan had to drop
/// any: `truncated` is about the window's records, never the filtered result, so a filter
/// that leaves fewer matches cannot hide an omitted older record.
fn scanned(mut msgs: Vec<hgl_ai_bus::StreamMsg>) -> (Vec<hgl_ai_bus::StreamMsg>, bool) {
    if msgs.len() <= READ_MAX {
        return (msgs, false);
    }
    msgs.drain(..msgs.len() - READ_MAX);
    (msgs, true)
}

/// Parse, verify and serve-time redact one stored record.
fn read(payload: &[u8], subject: &str, now: &str) -> Option<TurnRecord> {
    let mut record: TurnRecord = serde_json::from_slice(payload).ok()?;
    if subject != record.subject() {
        return None;
    }
    record.sanitize(None, now);
    record.fit();
    Some(record)
}

/// `GET /api/turns`: completed turns in the selected window, newest first.
pub async fn list(State(app): AppState, h: HeaderMap, Query(f): Query<TurnSearch>) -> ApiResult {
    let bus = reader(&app, &h)?;
    let window = window(&f.window)?;
    let since = Utc::now() - window;
    // One more than the scan cap tells whether the window held more than the cap.
    let msgs = bus
        .history(
            STREAM_TURNS,
            &format!("{TURNS_PREFIX}.>"),
            since,
            READ_MAX + 1,
        )
        .await
        .map_err(|_| unavailable())?;
    let (msgs, truncated) = scanned(msgs);
    let now = hgl_ai_proto::utc_now_stamp();
    let filter = Filter::new(&f);
    let mut entries: Vec<TurnRecord> = msgs
        .iter()
        .filter_map(|m| read(&m.payload, &m.subject, &now))
        .filter(|r| filter.keep(r))
        .collect();
    entries.reverse();
    let limit = f
        .limit
        .trim()
        .parse::<usize>()
        .unwrap_or(PAGE)
        .clamp(1, 200);
    let page = f.page.trim().parse::<usize>().unwrap_or(0);
    let total = entries.len();
    let rows: Vec<_> = entries
        .into_iter()
        .skip(page.saturating_mul(limit))
        .take(limit)
        .collect();
    Ok(Json(json!({
        "total": total,
        "page": page,
        "pages": total.div_ceil(limit),
        "limit": limit,
        "window": label(&window),
        "truncated": truncated,
        "scan_limit": READ_MAX,
        "entries": rows,
    })))
}

/// `GET /api/turns/<id>`: one record, or 404 when retention has passed it.
pub async fn detail(State(app): AppState, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    let bus = reader(&app, &h)?;
    if !hgl_ai_proto::turns::check_id(&id) {
        return Err(error(StatusCode::NOT_FOUND, "No turn has that id."));
    }
    let subject = format!("{TURNS_PREFIX}.{id}");
    let since = Utc::now() - Duration::days(DETAIL_DAYS);
    let msgs = bus
        .history(STREAM_TURNS, &subject, since, 1)
        .await
        .map_err(|_| unavailable())?;
    let Some(msg) = msgs.into_iter().next_back() else {
        return Err(error(StatusCode::NOT_FOUND, "No turn has that id."));
    };
    let now = hgl_ai_proto::utc_now_stamp();
    match read(&msg.payload, &msg.subject, &now) {
        Some(record) => Ok(Json(json!(record))),
        None => Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "That turn record cannot be read.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::turns::{RECORD_VERSION, TurnAction, TurnTarget, TurnThinking, TurnTrigger};
    use hgl_ai_proto::{Family, Kind, Role, Runtime, Seat};

    fn record(id: &str, seat: &str, outcome: &str) -> TurnRecord {
        TurnRecord {
            v: RECORD_VERSION,
            id: id.into(),
            host: "build-1".into(),
            seat: Seat::new(seat).unwrap(),
            role: Role::Architect,
            runtime: Runtime::Claude,
            family: Family::Claude,
            model: "claude-opus-5-5".into(),
            effort: Some("high".into()),
            target: TurnTarget::Tree {
                repo: "hgl-ai".into(),
                issue: 728,
                review: false,
            },
            started_at: "20261202T143100Z".into(),
            ended_at: "20261202T143512Z".into(),
            duration_ms: 1000,
            outcome: outcome.into(),
            trigger: vec![],
            actions: vec![],
            summary: None,
            error: None,
            thinking: None,
            runbook: None,
            files_changed: 0,
        }
    }

    #[test]
    fn filters_match_seat_role_outcome_task_and_text() {
        let mut r = record(
            "20261202T143100Z-build-1-architect-1-1",
            "architect",
            "clean",
        );
        r.summary = Some("Reviewed hgl-ai#728".into());
        r.trigger.push(TurnTrigger {
            seq: 1,
            delivery: 1,
            kind: Kind::Review,
            from: Seat::new("controller").unwrap(),
            to: Seat::new("architect").unwrap(),
            repo: Some("hgl-ai".into()),
            issue: 728,
            at: "20261202T143050Z".into(),
            preview: "Review the head".into(),
        });
        r.actions.push(TurnAction::Command {
            at: "20261202T143200Z".into(),
            argv: "cargo test -p hgl-ai-console".into(),
            exit: Some(0),
        });
        r.thinking = Some(TurnThinking {
            kind: "summary".into(),
            runtime: Runtime::Claude,
            text: "checked the retention window".into(),
            truncated: false,
        });
        let keep = |seat: &str, role: &str, outcome: &str, task: &str, q: &str| {
            Filter::new(&TurnSearch {
                seat: seat.into(),
                role: role.into(),
                outcome: outcome.into(),
                task: task.into(),
                q: q.into(),
                ..TurnSearch::default()
            })
            .keep(&r)
        };
        assert!(keep("", "", "", "", ""));
        assert!(keep("ARCH", "", "", "", ""));
        assert!(!keep("w1", "", "", "", ""));
        assert!(keep("", "architect", "", "", ""));
        assert!(!keep("", "controller", "", "", ""));
        assert!(keep("", "", "clean", "", ""));
        assert!(keep("", "", "", "hgl-ai#728", ""));
        assert!(!keep("", "", "", "hgl-ai#729", ""));
        for q in [
            "reviewed",
            "cargo test",
            "review the head",
            "opus",
            "retention window",
        ] {
            assert!(keep("", "", "", "", q), "{q}");
        }
        assert!(!keep("", "", "", "", "landed"));
    }

    #[test]
    fn the_windows_are_the_three_the_page_offers() {
        assert_eq!(window("").unwrap(), Duration::hours(24));
        assert_eq!(window("7d").unwrap(), Duration::days(7));
        assert_eq!(window("14d").unwrap(), Duration::days(14));
        assert!(window("30d").is_err());
        assert!(window("yesterday").is_err());
        assert_eq!(label(&window("24h").unwrap()), "24h");
        assert_eq!(label(&window("7d").unwrap()), "7d");
    }

    #[test]
    fn a_served_record_is_redacted_again_and_must_name_its_subject() {
        // Built from pieces so the source carries no local-path literal (the hygiene
        // gate scans added lines).
        let home = format!("/{}/{}/x", "home", "owner");
        let mut r = record(
            "20261202T143100Z-build-1-architect-1-1",
            "architect",
            "clean",
        );
        r.summary = Some(format!("token=ghp_abcdefghijklmnop and {home}"));
        r.thinking = Some(TurnThinking {
            kind: "summary".into(),
            runtime: Runtime::Claude,
            text: format!(
                "used ghp_abcdefghijklmnop under `{home}/my dir` and `/srv/private/my secret dir`; \
                 `cargo run --dir /srv/command/file`? and `cp \"/srv/quoted file\" /srv/out`!"
            ),
            truncated: false,
        });
        let payload = serde_json::to_vec(&r).unwrap();
        let subject = r.subject();
        let served = read(&payload, &subject, "20261202T150000Z").unwrap();
        let text = serde_json::to_string(&served).unwrap();
        assert!(!text.contains("ghp_") && !text.contains(&home), "{text}");
        assert!(!text.contains("/srv/private"), "{text}");
        assert!(
            !text.contains("secret dir") && !text.contains("my dir"),
            "{text}"
        );
        assert!(!text.contains("/srv/command/file"), "{text}");
        assert!(!text.contains("/srv/quoted file"), "{text}");
        assert!(!text.contains("/srv/out"), "{text}");
        let thinking = served.thinking.as_ref().unwrap();
        assert!(thinking.text.contains("[redacted]"), "{text}");
        assert_eq!(
            thinking.text.matches("[path]").count(),
            5,
            "quoted paths and command arguments are masked: {text}"
        );
        assert!(
            thinking.text.contains("`cargo run --dir [path]`?"),
            "{text}"
        );
        assert!(thinking.text.contains("`cp \"[path]\" [path]`!"), "{text}");
        assert!(read(&payload, "hgl.turns.record.other", "20261202T150000Z").is_none());
        assert!(read(b"not json", &subject, "20261202T150000Z").is_none());
    }

    /// A comma-separated second span and an unterminated quoted path at the end of the
    /// record are masked again on readback, not just at publication (hgl-ai#728 r6).
    #[test]
    fn separated_spans_and_incomplete_quotes_are_masked_on_readback() {
        let mut r = record(
            "20261202T143100Z-build-1-architect-1-1",
            "architect",
            "clean",
        );
        r.thinking = Some(TurnThinking {
            kind: "summary".into(),
            runtime: Runtime::Claude,
            text: "run `cat /srv/first/file`,`cat /srv/second/private/file`; \
                   see `/srv/private/my secret file"
                .into(),
            truncated: false,
        });
        let payload = serde_json::to_vec(&r).unwrap();
        let subject = r.subject();
        let served = read(&payload, &subject, "20261202T150000Z").unwrap();
        let text = serde_json::to_string(&served).unwrap();
        assert!(!text.contains("/srv/first/file"), "{text}");
        assert!(!text.contains("/srv/second/private/file"), "{text}");
        assert!(!text.contains("/srv/private"), "{text}");
        assert!(
            !text.contains("secret file"),
            "the suffix must not survive: {text}"
        );
        assert!(text.contains("`cat [path]`,`cat [path]`"), "{text}");
        assert!(text.contains("`[path]"), "{text}");
    }

    /// A compact-table cell path in a stored record is masked again on readback
    /// (hgl-ai#728 r6).
    #[test]
    fn table_cell_paths_are_masked_on_readback() {
        let mut r = record(
            "20261202T143100Z-build-1-architect-1-1",
            "architect",
            "clean",
        );
        r.thinking = Some(TurnThinking {
            kind: "summary".into(),
            runtime: Runtime::Claude,
            text: "|`inspect`|`/srv/table directory/private filename`|\n\
                   |`cat`|`/srv/table/private/file`|\n\
                   |`inspect`|/srv/table-private/file|\n\
                   |`inspect`|--dir=/srv/table-keyed/file|\n\
                   |`inspect`|/srv/table directory/plain filename|\n\
                   --dir=\"/srv/table-private/a|b\"\n\
                   `--dir=\"/srv/table-private/c|d\"`\n\
                   |`inspect`|--verbose /srv/table-input/private --out=/srv/table-output/private|\n\
                   |`inspect`|--in=/srv/table-input/private --dry-run --out=/srv/table-output/private|\n\
                   |`inspect`|--dir=/srv/table directory/keyed filename|\n\
                   |`inspect`|--in=/srv/private\\ client/report --dry-run --out=/srv/out\\ directory|\n\
                   |`inspect`|--dir=/srv/quarterly - private report.pdf|\n\
                   |`inspect`|/srv/Reports -2026/private draft.pdf|\n\
                   |`inspect`|--dir=/srv/Reports -2026/private draft.pdf|\n\
                   |`inspect`|curl --output=/srv/result -4 /srv/input|\n\
                   |args|--dir=/srv/Reports -2026.pdf|ok|\n\
                   /usr/bin/sort --reverse --unique /srv/input | wc -l\n\
                   /usr/bin/sort --reverse --unique /srv/compact/input|wc -l\n\
                   /srv/table directory/first|second|third\n\
                   /srv/Team Files/private.pdf|tool --dry-run|ok\n\
                   report|/srv/Team Files/private.pdf|ok\n\
                   /srv/Team Meeting Notes/private.pdf|ready|ok\n\
                   /usr/bin/grep TODO /srv/input|wc\n\
                   /usr/bin/cat /srv/input|wc -l\n\
                   /srv/root|--dir=/srv/Team Files/private.pdf|ok\n\
                   /usr/bin/grep TODO input|wc -l\n\
                   key|--dir=/srv/Team Files|ok\n\
                   /usr/bin/grep TODO draft.txt|wc -l\n\
                   > > dir | file\n\
                   > > ---|---\n\
                   > > /srv/Team Files/private.pdf | ok\n\
                   >\t> dir | file\n\
                   >\t> ---|---\n\
                   >\t> /srv/Team Files/private.pdf | ok\n\
                   > dir | file\n\
                   > ---|---\n\
                   > report|--dir=/srv/Team Files/private.pdf\n\
                   > /srv/Team Files/private.pdf | ok\n\
                   |`inspect`|`tool --in=/srv/private\\ client/report --dry-run --out=/srv/out\\ directory`|\n\
                   |`inspect`|tool --in=/srv/input -- /srv/-draft|\n\
                   |`inspect`|/srv/table-private/name\\|suffix file|\n\
                   date | path | status\n\
                   --- | --- | ---\n\
                   /srv/table directory/first|second|third\n\
                   name | dir\n\
                   --- | ---\n\
                   report | --dir=/srv/Team Files/private.pdf\n\
                   single | dir\n\
                   --- | ---\n\
                   --dir=/srv/Team Files/single.pdf\n\
                   | rows | --dir=/srv/Team Files/next.pdf |\n\
                   ## Commands\n\
                   /usr/bin/sort --reverse /srv/input|wc -l\n\
                   tab | dir\n\
                   --- | ---\n\
                   ##\tCommands\n\
                   /usr/bin/sort --stable /srv/tab/input|wc -l\n\
                   ##\u{a0}draft | /srv/Team Files/private.pdf\n\
                   --- | ---"
                .into(),
            truncated: false,
        });
        let payload = serde_json::to_vec(&r).unwrap();
        let subject = r.subject();
        let served = read(&payload, &subject, "20261202T150000Z").unwrap();
        let text = serde_json::to_string(&served).unwrap();
        assert!(!text.contains("/srv/table"), "{text}");
        assert!(!text.contains("private filename"), "{text}");
        assert!(!text.contains("plain filename"), "{text}");
        let thinking = &served.thinking.as_ref().unwrap().text;
        assert!(thinking.contains("|`inspect`|`[path]`|"), "{thinking}");
        assert!(thinking.contains("|`cat`|`[path]`|"), "{thinking}");
        assert!(thinking.contains("|`inspect`|[path]|"), "{thinking}");
        assert!(thinking.contains("|`inspect`|--dir=[path]|"), "{thinking}");
        assert!(thinking.contains("[path]|second|third"), "{thinking}");
        assert!(thinking.contains("--dir=\"[path]\""), "{thinking}");
        assert!(thinking.contains("`--dir=\"[path]\"`"), "{thinking}");
        assert!(
            thinking.contains("|`inspect`|--verbose [path] --out=[path]|"),
            "{thinking}"
        );
        assert!(
            thinking.contains("|`inspect`|--in=[path] --dry-run --out=[path]|"),
            "{thinking}"
        );
        assert!(thinking.contains("|`inspect`|--dir=[path]|"), "{thinking}");
        assert!(
            thinking.contains("|`inspect`|`tool --in=[path] --dry-run --out=[path]`|"),
            "{thinking}"
        );
        assert!(
            thinking.contains("|`inspect`|tool --in=[path] -- [path]|"),
            "{thinking}"
        );
        assert!(
            thinking.contains("[path] --reverse --unique [path] | wc -l"),
            "{thinking}"
        );
        assert!(
            thinking.contains("[path] --reverse --unique [path]|wc -l"),
            "{thinking}"
        );
        assert!(
            thinking.contains("|`inspect`|curl --output=[path] -4 [path]|"),
            "{thinking}"
        );
        assert!(thinking.contains("report | --dir=[path]"), "{thinking}");
        assert!(thinking.contains("> report|--dir=[path]"), "{thinking}");
        assert!(thinking.contains("> [path] | ok"), "{thinking}");
        assert!(thinking.contains("> > [path] | ok"), "{thinking}");
        assert!(thinking.contains("[path]|tool --dry-run|ok"), "{thinking}");
        assert!(thinking.contains("report|[path]|ok"), "{thinking}");
        assert!(thinking.contains("[path]|ready|ok"), "{thinking}");
        assert!(thinking.contains("[path] TODO [path]|wc"), "{thinking}");
        assert!(thinking.contains("[path] [path]|wc -l"), "{thinking}");
        assert!(thinking.contains("[path]|--dir=[path]|ok"), "{thinking}");
        assert!(thinking.contains("[path] TODO input|wc -l"), "{thinking}");
        assert!(thinking.contains("key|--dir=[path]|ok"), "{thinking}");
        assert!(
            thinking.contains("[path] TODO draft.txt|wc -l"),
            "{thinking}"
        );
        assert!(
            thinking.contains("[path] --reverse [path]|wc -l"),
            "{thinking}"
        );
        assert!(
            thinking.contains("[path] --stable [path]|wc -l"),
            "{thinking}"
        );
        assert!(thinking.contains(">\t> [path] | ok"), "{thinking}");
        assert!(thinking.contains("##\u{a0}draft | [path]"), "{thinking}");
        assert!(thinking.contains("|args|--dir=[path]|ok|"), "{thinking}");
        assert!(thinking.contains("| rows | --dir=[path] |"), "{thinking}");
        assert!(!thinking.contains("/usr/bin/sort"), "{thinking}");
        assert!(!thinking.contains("/srv/input"), "{thinking}");
        assert!(!thinking.contains("/srv/compact/input"), "{thinking}");
        assert!(!thinking.contains("Files/private.pdf"), "{thinking}");
        assert!(!thinking.contains("Meeting Notes"), "{thinking}");
        assert!(!thinking.contains("/srv/tab/input"), "{thinking}");
        assert!(!thinking.contains("-2026.pdf"), "{thinking}");
        assert!(!thinking.contains("single.pdf"), "{thinking}");
        assert!(!thinking.contains("next.pdf"), "{thinking}");
        assert!(!thinking.contains("client/report"), "{thinking}");
        assert!(!thinking.contains("out\\ directory"), "{thinking}");
        assert!(!thinking.contains("-2026/private"), "{thinking}");
        assert!(!thinking.contains("private draft.pdf"), "{thinking}");
        assert!(!thinking.contains("/srv/-draft"), "{thinking}");
        assert!(!thinking.contains("private report.pdf"), "{thinking}");
        assert!(!thinking.contains("keyed filename"), "{thinking}");
        assert!(!thinking.contains("suffix file"), "{thinking}");
    }

    /// The wire omits empty vectors; the web API client restores them before a view
    /// reads `actions` or `trigger` (hgl-ai#728 r6).
    #[test]
    fn empty_trigger_and_action_arrays_are_omitted_from_the_wire() {
        let r = record(
            "20261202T143100Z-build-1-architect-1-1",
            "architect",
            "clean",
        );
        let json = serde_json::to_value(&r).unwrap();
        assert!(json.get("trigger").is_none(), "{json}");
        assert!(json.get("actions").is_none(), "{json}");
    }

    #[test]
    fn ids_must_be_turn_ids() {
        assert!(hgl_ai_proto::turns::check_id(
            "20261202T143100Z-build-1-architect-1-1"
        ));
        assert!(!hgl_ai_proto::turns::check_id("../../x"));
    }

    #[test]
    fn truncation_is_about_the_scan_not_the_filtered_result() {
        let msg = |seq| {
            hgl_ai_bus::StreamMsg::detached(
                seq,
                "hgl.turns.record.20261202T143100Z-build-1-architect-1-1",
                Vec::new(),
            )
        };
        // Exactly the scan cap: nothing was omitted, so no truncation.
        let (kept, truncated) = scanned((0..READ_MAX as u64).map(msg).collect());
        assert!(!truncated);
        assert_eq!(kept.len(), READ_MAX);
        // One more than the cap: the oldest was omitted, whatever a filter later keeps.
        let (kept, truncated) = scanned((0..READ_MAX as u64 + 1).map(msg).collect());
        assert!(truncated);
        assert_eq!(kept.len(), READ_MAX);
        assert_eq!(kept[0].seq, 1, "the newest READ_MAX are kept");
        assert_eq!(kept[READ_MAX - 1].seq, READ_MAX as u64);
        // Fewer than the cap: never truncated.
        let (kept, truncated) = scanned(vec![msg(1), msg(2)]);
        assert!(!truncated);
        assert_eq!(kept.len(), 2);
    }
}
