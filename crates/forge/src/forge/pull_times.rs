//! [`PullTimes`] of a `pulls/N` answer, as Forgejo and GitHub both shape it.

use serde_json::Value;

use super::{PullTimes, parse_time};
use crate::Result;

/// The times and size of the pull request `number` that `v` answers for.
pub(super) fn parse(v: &Value, number: u64) -> Result<PullTimes> {
    let bad = || crate::invalid("invalid pull request response");
    let text = |pointer: &str| v.pointer(pointer).and_then(Value::as_str);
    let count = |name: &str| v.get(name).and_then(Value::as_u64);
    if count("number") != Some(number) {
        return Err(bad());
    }
    let merged = v.get("merged").and_then(Value::as_bool).ok_or_else(bad)?;
    Ok(PullTimes {
        number,
        head: text("/head/sha")
            .filter(|h| hgl_ai_proto::check_head(h).is_ok())
            .ok_or_else(bad)?
            .to_owned(),
        branch: text("/head/ref").ok_or_else(bad)?.to_owned(),
        created_at: text("/created_at").and_then(parse_time),
        merged_at: text("/merged_at").filter(|_| merged).and_then(parse_time),
        changed_lines: count("additions")
            .zip(count("deletions"))
            .and_then(|(a, d)| a.checked_add(d)),
        body: text("/body").unwrap_or_default().to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::parse;
    use serde_json::json;

    /// Forgejo's answer, as the fleet's `gh` stand-in passes it on: no `mergeable_state`.
    #[test]
    fn times_and_size_need_none_of_the_merge_fields() {
        let mut pr = json!({"number": 7, "merged": true, "additions": 29, "deletions": 3,
            "created_at": "2026-12-11T15:51:22+04:00", "merged_at": "2026-12-11T16:49:19+04:00",
            "head": {"sha": "1111111111111111111111111111111111111111", "ref": "codex/q5-x"},
            "body": "Closes #5."});
        let times = parse(&pr, 7).unwrap();
        let utc = |at: Option<chrono::DateTime<chrono::Utc>>| at.unwrap().to_rfc3339();
        assert_eq!(utc(times.created_at), "2026-12-11T11:51:22+00:00");
        assert_eq!(utc(times.merged_at), "2026-12-11T12:49:19+00:00");
        assert_eq!(times.changed_lines, Some(32));
        assert_eq!(times.body, "Closes #5.");
        assert!(parse(&pr, 8).is_err());
        // A closed, unmerged pull request has no merge time; a missing count, no size.
        pr["merged"] = json!(false);
        pr.as_object_mut().unwrap().remove("deletions");
        let times = parse(&pr, 7).unwrap();
        assert_eq!((times.merged_at, times.changed_lines), (None, None));
    }
}
