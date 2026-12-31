//! Shared landing evidence. Readers decode and deduplicate events and
//! decide which evidence to keep for each visit.
mod visit;
pub use visit::{Change, Transition, Visit};

use serde_json::Value;

/// Labels that establish tier 3 even after they cease to be current.
pub fn raises_tier(label: &str) -> bool {
    ["risk:sensitive", "tier-3"]
        .iter()
        .any(|name| label.eq_ignore_ascii_case(name))
}

/// Both routing and landing start at tier 2 and use the same path and risk floor.
pub fn minimum_tier<'a>(
    files: impl IntoIterator<Item = &'a String>,
    prefixes: &[String],
    high: bool,
) -> u8 {
    if high
        || files
            .into_iter()
            .any(|path| prefixes.iter().any(|p| path.starts_with(p)))
    {
        3
    } else {
        2
    }
}

/// Callers select entries, join lines and apply output limits or markup.
#[derive(Clone, Copy)]
pub enum ExceptionStyle {
    Status,
    Comment,
}

impl ExceptionStyle {
    /// Render one entry, even if another entry names the same proof.
    /// Status requires a kind and proof. Comments keep missing fields blank.
    pub fn line(self, entry: &Value) -> Option<String> {
        let kind = entry["kind"].as_str();
        let proof = entry["proof"].as_str();
        let (kind, proof, dash) = match self {
            Self::Status => (kind?, proof?, " - "),
            Self::Comment => (kind.unwrap_or_default(), proof.unwrap_or_default(), " — "),
        };
        let mut line = format!("{kind} {proof}");
        for (field, prefix) in [("by", " by "), ("until", " until "), ("reason", dash)] {
            if let Some(value) = entry[field].as_str() {
                line.push_str(prefix);
                line.push_str(value);
            }
        }
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::ExceptionStyle::{Comment, Status};
    use serde_json::json;

    #[test]
    fn omission_and_supporting_waiver_keep_their_own_attribution() {
        let entries = [
            json!({"kind":"omitted","proof":"tested","by":"owner","reason":"restoration"}),
            json!({"kind":"waived","proof":"tested","by":"operator",
                   "reason":"offline","until":"20261230T120000Z"}),
        ];
        let status = entries.each_ref().map(|e| Status.line(e).unwrap());
        let comment = entries.each_ref().map(|e| Comment.line(e).unwrap());
        assert_eq!(
            status.join(". "),
            concat!(
                "omitted tested by owner - restoration. ",
                "waived tested by operator until 20261230T120000Z - offline"
            )
        );
        assert_eq!(
            comment.join("\n"),
            concat!(
                "omitted tested by owner — restoration\n",
                "waived tested by operator until 20261230T120000Z — offline"
            )
        );
    }
}
