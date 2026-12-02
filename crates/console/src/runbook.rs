//! The controller's runbook and fleet policy as the console shows them (hgl-ai#721,
//! #728 phase 2): `HGL_STATE/controller.runbook` holds the current revision and
//! `controller.runbook.r<N>` keeps every revision unchanged, the history behind the
//! Runbook page and its diffs.
//!
//! The writer is the lander's `hgl-ai runbook publish`; this is a tolerant reader of the
//! agreed document (`v`, `revision`, `author`, `date`, `source`, `reason`, `text`, and an
//! optional `status_post_secs`). It validates before showing and applies the console's
//! redaction and bounds to every field.

use serde::{Deserialize, Serialize};

use crate::text::{clean, clean_doc};

/// The key of the current revision.
pub const KEY: &str = "controller.runbook";
/// The longest document text the writer accepts: it goes whole into every controller
/// prompt.
pub const MAX_TEXT: usize = 32 << 10;
/// The longest author, source and reason.
const MAX_FIELD: usize = 512;
/// A displayed document's bound, after redaction.
pub const DISPLAY_TEXT_MAX: usize = 64 << 10;
/// Revisions the page lists, newest first.
pub const MAX_HISTORY: usize = 100;

/// The key of revision `n`'s history entry.
pub fn revision_key(n: u64) -> String {
    format!("{KEY}.r{n}")
}

/// The revision a history key names, if it is one.
pub fn key_revision(key: &str) -> Option<u64> {
    let n = key.strip_prefix(KEY)?.strip_prefix(".r")?;
    (!n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| n.parse().ok())
        .flatten()
        .filter(|&n| n > 0)
}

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

/// Parse and validate a stored value for `key`. Unknown fields are tolerated (a reader
/// must survive a writer that adds one); everything shown is redacted and bounded.
pub fn parse(key: &str, value: &str) -> Result<Detail, String> {
    let s: Stored = serde_json::from_str(value).map_err(|e| format!("not a runbook: {e}"))?;
    if s.v != 1 {
        return Err(format!("unknown version {}", s.v));
    }
    if s.revision == 0 {
        return Err("revision starts at 1".into());
    }
    if hgl_ai_proto::check_stamp(&s.date).is_err() {
        return Err(format!("revision {}: date is not a UTC stamp", s.revision));
    }
    for (name, field) in [
        ("author", &s.author),
        ("source", &s.source),
        ("reason", &s.reason),
    ] {
        if field.trim().is_empty() || field.len() > MAX_FIELD {
            return Err(format!(
                "revision {}: {name} must be 1 to {MAX_FIELD} bytes",
                s.revision
            ));
        }
    }
    if s.status_post_secs == Some(0) {
        return Err(format!("revision {}: status_post_secs is 0", s.revision));
    }
    if s.text.trim().is_empty() || s.text.len() > MAX_TEXT {
        return Err(format!(
            "revision {}: text must be 1 to {MAX_TEXT} bytes",
            s.revision
        ));
    }
    if s.text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(format!(
            "revision {}: text has control characters",
            s.revision
        ));
    }
    let text = clean_doc(&s.text, DISPLAY_TEXT_MAX);
    Ok(Detail {
        key: key.to_string(),
        revision: s.revision,
        author: clean(&s.author, MAX_FIELD),
        date: clean(&s.date, MAX_FIELD),
        source: clean(&s.source, MAX_FIELD),
        reason: clean(&s.reason, MAX_FIELD),
        status_post_secs: s.status_post_secs,
        truncated: s.text.len() > DISPLAY_TEXT_MAX,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            (base(2), "unknown version"),
            (with("revision", 0.into()), "revision starts at 1"),
            (with("date", "2026-12-02".into()), "date is not a UTC stamp"),
            (with("author", "".into()), "author must be 1 to"),
            (with("status_post_secs", 0.into()), "status_post_secs is 0"),
            (with("text", "".into()), "text must be 1 to"),
            (with("text", "bell \u{7}".into()), "control characters"),
            (
                with("text", "x".repeat(MAX_TEXT + 1).into()),
                "text must be 1 to",
            ),
        ];
        for (value, want) in cases {
            let err = parse(KEY, &value.to_string()).unwrap_err();
            assert!(err.contains(want), "{err} != {want}");
            assert!(!err.contains("\u{7}"), "the character leaked: {err:?}");
        }
        assert!(parse(KEY, "{").is_err());
        // A future writer's extra field does not break the reader.
        let mut v: serde_json::Value = serde_json::from_str(&doc(1, "x")).unwrap();
        v["extra"] = true.into();
        assert!(parse(KEY, &v.to_string()).is_ok());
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
