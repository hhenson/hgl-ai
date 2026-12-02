//! The controller's runbook and fleet policy as the console shows them (hgl-ai#721,
//! #728 phase 2): `HGL_STATE/controller.runbook` holds the current revision and
//! `controller.runbook.r<N>` keeps every revision unchanged, the history behind the
//! Runbook page and its diffs.
//!
//! The writer is the lander's `hgl-ai runbook publish`; its contract lives in
//! [`hgl_ai_proto::runbook`]. This reader reuses that key scheme, limits and
//! validation, and parses through a local struct that ignores unknown fields: the page
//! must keep working when a later writer adds one, while the writer still refuses it.

use serde::{Deserialize, Serialize};

use crate::text::{clean, clean_doc};
use hgl_ai_proto::runbook::Runbook;
pub use hgl_ai_proto::runbook::{KEY, MAX_FIELD, key_revision, revision_key};

/// A displayed document's bound, after redaction.
pub const DISPLAY_TEXT_MAX: usize = 64 << 10;
/// Revisions the page lists, newest first.
pub const MAX_HISTORY: usize = 100;

/// What the page shows of one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Detail {
    pub key: String,
    pub revision: u64,
    pub author: String,
    pub date: String,
    pub source: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_post_secs: Option<u64>,
    pub text: String,
    pub truncated: bool,
}

/// A history row: the revision's metadata, without its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Meta {
    pub key: String,
    pub revision: u64,
    pub author: String,
    pub date: String,
    pub source: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_post_secs: Option<u64>,
}

impl Detail {
    pub fn meta(&self) -> Meta {
        Meta {
            key: self.key.clone(),
            revision: self.revision,
            author: self.author.clone(),
            date: self.date.clone(),
            source: self.source.clone(),
            reason: self.reason.clone(),
            status_post_secs: self.status_post_secs,
        }
    }
}

/// The stored document, before validation.
#[derive(Deserialize)]
struct Stored {
    v: u32,
    revision: u64,
    author: String,
    date: String,
    source: String,
    reason: String,
    text: String,
    #[serde(default)]
    status_post_secs: Option<u64>,
}

/// Parse and validate a stored value for `key` with the writer's own validation.
/// Unknown fields are tolerated (a reader must survive a writer that adds one);
/// everything shown is redacted and bounded.
pub fn parse(key: &str, value: &str) -> Result<Detail, String> {
    let s: Stored = serde_json::from_str(value).map_err(|e| format!("runbook: {e}"))?;
    let doc = Runbook {
        v: s.v,
        revision: s.revision,
        author: s.author,
        date: s.date,
        source: s.source,
        reason: s.reason,
        text: s.text,
        status_post_secs: s.status_post_secs,
    };
    doc.validate()?;
    let text = clean_doc(&doc.text, DISPLAY_TEXT_MAX);
    Ok(Detail {
        key: key.to_string(),
        revision: doc.revision,
        author: clean(&doc.author, MAX_FIELD),
        date: clean(&doc.date, MAX_FIELD),
        source: clean(&doc.source, MAX_FIELD),
        reason: clean(&doc.reason, MAX_FIELD),
        status_post_secs: doc.status_post_secs,
        truncated: doc.text.len() > DISPLAY_TEXT_MAX,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::runbook::MAX_TEXT;

    fn doc(revision: u64, text: &str) -> String {
        serde_json::json!({
            "v": 1, "revision": revision, "author": "controller",
            "date": "20261202T140000Z",
            "source": "hgl-ai@0123abcd skill/controller-runbook.md",
            "reason": "add phase tracking", "text": text,
            "status_post_secs": 10_800,
        })
        .to_string()
    }

    #[test]
    fn a_document_round_trips_with_its_key_and_metadata() {
        let d = parse(KEY, &doc(3, "# Runbook\n\n- tick\n")).unwrap();
        assert_eq!(d.key, KEY);
        assert_eq!(d.revision, 3);
        assert_eq!(d.author, "controller");
        assert_eq!(d.status_post_secs, Some(10_800));
        assert_eq!(d.text, "# Runbook\n\n- tick\n");
        assert!(!d.truncated);
        assert_eq!(
            d.meta(),
            Meta {
                key: KEY.into(),
                revision: 3,
                author: "controller".into(),
                date: "20261202T140000Z".into(),
                source: "hgl-ai@0123abcd skill/controller-runbook.md".into(),
                reason: "add phase tracking".into(),
                status_post_secs: Some(10_800),
            }
        );
    }

    #[test]
    fn credentials_and_home_paths_are_redacted_before_display() {
        // Built from pieces so the source carries no local-path literal (the hygiene
        // gate scans added lines), as crates/gh/src/precheck.rs does for its own test.
        let home = format!("/{}/{}/notes.md", "home", "someone");
        let d = parse(
            KEY,
            &doc(1, &format!("# Runbook\n\ntoken=synthetic-secret {home}\n")),
        )
        .unwrap();
        assert!(!d.text.contains("synthetic-secret"), "{}", d.text);
        assert!(!d.text.contains(&home), "{}", d.text);
        assert!(d.text.contains("# Runbook"));
    }

    #[test]
    fn a_bad_document_is_refused_with_a_reason_not_its_content() {
        let base = |v: u32| {
            serde_json::json!({
                "v": v, "revision": 1, "author": "a", "date": "20261202T140000Z",
                "source": "s", "reason": "r", "text": "x"
            })
        };
        let with = |field: &str, value: serde_json::Value| {
            let mut v = base(1);
            v[field] = value;
            v
        };
        let cases: [(serde_json::Value, &str); 8] = [
            (base(2), "runbook: unknown version"),
            (with("revision", 0.into()), "runbook: revision starts at 1"),
            (
                with("date", "2026-12-02".into()),
                "runbook: date is not a UTC stamp",
            ),
            (
                with("author", "".into()),
                "runbook: author must be one line of 1 to",
            ),
            (
                with("status_post_secs", 0.into()),
                "runbook: status_post_secs must be positive",
            ),
            (with("text", "".into()), "runbook: text must be 1 to"),
            (
                with("text", "bell \u{7}".into()),
                "runbook: text has control characters",
            ),
            (
                with("text", "x".repeat(MAX_TEXT + 1).into()),
                "runbook: text must be 1 to",
            ),
        ];
        for (value, want) in cases {
            let err = parse(KEY, &value.to_string()).unwrap_err();
            assert!(err.contains(want), "{err} != {want}");
            assert!(!err.contains("\u{7}"), "the character leaked: {err:?}");
            // The reader refuses exactly what the writer's own contract refuses.
            assert!(
                Runbook::parse(&value.to_string()).is_err(),
                "{value} was read as valid"
            );
        }
        assert!(parse(KEY, "{").is_err());
    }

    /// The console reader keeps its tolerance for unknown fields even though the shared
    /// writer contract denies them: a later writer's extra field must not blank the page.
    #[test]
    fn the_reader_tolerates_an_unknown_field_the_writer_refuses() {
        let mut v: serde_json::Value = serde_json::from_str(&doc(1, "x")).unwrap();
        v["extra"] = true.into();
        let json = v.to_string();
        assert!(
            Runbook::parse(&json).is_err(),
            "the writer's contract denies an unknown field"
        );
        assert!(
            parse(KEY, &json).is_ok(),
            "the reader must survive a later writer's field"
        );
    }

    #[test]
    fn history_keys_name_their_revision() {
        assert_eq!(revision_key(7), "controller.runbook.r7");
        assert_eq!(key_revision("controller.runbook.r7"), Some(7));
        for bad in [
            "controller.runbook",
            "controller.runbook.r",
            "controller.runbook.r0",
            "controller.runbook.r07",
            "controller.runbook.rx",
            "controller.runbookr7",
        ] {
            assert_eq!(key_revision(bad), None, "{bad}");
        }
    }
}
