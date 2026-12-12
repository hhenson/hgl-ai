//! What the owner reads before a rule goes live (hgl-ai#1751, #1763): the fixed list
//! from the code's table, then each rule with its counts. Generated; nothing in it is
//! typed twice.

use std::collections::BTreeMap;
use std::fmt::Write;

use chrono::{DateTime, Utc};

use super::{ScreenMode, ScreenRule, fixed};

/// A rule moves to `act` after this many shadow decisions, or after the shadow
/// record spans [`SHADOW_DAYS`], whichever comes first.
pub const SHADOW_DECISIONS: u64 = 200;
pub const SHADOW_DAYS: i64 = 7;

/// What the log holds for one rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuleCounts {
    /// Every decision that named the rule.
    pub decisions: u64,
    /// Those made in shadow.
    pub shadow: u64,
    /// When the first shadow decision was logged.
    pub first_shadow: Option<DateTime<Utc>>,
}

impl RuleCounts {
    /// 200 shadow decisions, or 7 days since the first one.
    pub fn shadow_record_met(&self, now: DateTime<Utc>) -> bool {
        self.shadow >= SHADOW_DECISIONS
            || self.shadow > 0
                && self
                    .first_shadow
                    .is_some_and(|first| now - first >= chrono::Duration::days(SHADOW_DAYS))
    }

    fn record(&self, now: DateTime<Utc>) -> String {
        let days = self
            .first_shadow
            .map_or(0, |first| (now - first).num_days().max(0));
        format!(
            "shadow record {} of {SHADOW_DECISIONS} decisions, {days} of {SHADOW_DAYS} days{}",
            self.shadow,
            if self.shadow_record_met(now) {
                " (met)"
            } else {
                ""
            }
        )
    }
}

/// Misroutes are recorded by `screen reopen` (hgl-ai#1766); until then the listing says so.
const MISROUTES: &str = "misroutes not recorded yet (hgl-ai#1766)";

fn state(rule: &ScreenRule, now: DateTime<Utc>) -> &'static str {
    if rule.retired_at.is_some() {
        "retired"
    } else if rule.is_active(now) {
        "active"
    } else {
        "expired"
    }
}

/// One field of a rule. A one-line text follows its label. A text with more lines (a
/// reply may) is a literal block inside the field, fenced longer than any run of
/// backticks in it, so its Markdown cannot change the listing's structure.
fn line(out: &mut String, label: &str, text: &str) {
    if text.is_empty() {
        return;
    }
    if !text.contains(['\n', '\r']) {
        let _ = writeln!(out, "- {label}: {text}");
        return;
    }
    let mut run = 0;
    let mut longest = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    let _ = writeln!(out, "- {label}:\n\n  {fence}");
    // A renderer breaks a line at a bare CR as at an LF: one line break, then each line.
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    for l in text.lines() {
        if l.is_empty() {
            out.push('\n');
        } else {
            let _ = writeln!(out, "  {l}");
        }
    }
    let _ = writeln!(out, "  {fence}\n");
}

/// The document: the fixed list, what the first stage never does, then each rule in
/// ID order. Text from a rule is one line by validation. Without `counts` (they were
/// not read) no rule has a `Counts` line: a count is never shown as zero unread.
pub fn markdown(
    rules: &[ScreenRule],
    counts: Option<&BTreeMap<String, RuleCounts>>,
    now: DateTime<Utc>,
) -> String {
    let mut out = String::from(
        "# First-stage controller rules\n\n\
         ## Always the main controller, at once\n\n\
         Fixed in code; no rule, setting or model answer changes it.\n\n",
    );
    for (i, item) in fixed::ITEMS.iter().enumerate() {
        let _ = write!(out, "{}. {}", i + 1, item.text);
        if let Some(issue) = item.pending {
            let _ = write!(out, " *Not yet checked by code: {issue}.*");
        }
        out.push('\n');
    }
    let _ = write!(
        out,
        "\n## What the first stage never does\n\n{}\n",
        fixed::NEVER
    );
    out.push_str("\n## Rules\n");
    let mut rules: Vec<&ScreenRule> = rules.iter().collect();
    rules.sort_by(|a, b| a.id.cmp(&b.id));
    if rules.is_empty() {
        out.push_str("\nNo rules.\n");
    }
    for rule in rules {
        let mode = match rule.mode {
            ScreenMode::Shadow => "shadow",
            ScreenMode::Act => "act",
        };
        let _ = write!(out, "\n### {} ({mode}, {})\n\n", rule.id, state(rule, now));
        let kinds: Vec<String> = rule.kinds.iter().map(ToString::to_string).collect();
        let roles: Vec<String> = rule.roles.iter().map(ToString::to_string).collect();
        line(
            &mut out,
            "Applies to",
            &format!("{} from {}", kinds.join(", "), roles.join(", ")),
        );
        line(&mut out, "When", &rule.when);
        line(&mut out, "Code checks", &rule.checks);
        let does = if rule.does.is_empty() {
            rule.action.word().to_owned()
        } else {
            format!("{}: {}", rule.action.word(), rule.does)
        };
        line(&mut out, "Does", &does);
        line(&mut out, "Reply", &rule.reply);
        line(&mut out, "Main controller instead", &rule.escalate);
        line(&mut out, "Cites", &rule.cites);
        line(&mut out, "Expires", &rule.expires);
        if let Some(thread) = &rule.act_thread {
            line(&mut out, "Owner thread", thread);
        }
        if let Some(reason) = &rule.shadow_reason {
            line(&mut out, "Back in shadow because", reason);
        }
        if let Some(counts) = counts {
            let counts = counts.get(&rule.id).copied().unwrap_or_default();
            line(
                &mut out,
                "Counts",
                &format!(
                    "{} decisions; {}; {MISROUTES}",
                    counts.decisions,
                    counts.record(now)
                ),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_stamp;

    fn now() -> DateTime<Utc> {
        parse_stamp("20261215T000000Z").unwrap()
    }

    fn rules() -> Vec<ScreenRule> {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/screen_rules_draft1.json"
        ))
        .unwrap()
    }

    #[test]
    fn the_record_is_200_decisions_or_7_days() {
        let first = now() - chrono::Duration::days(3);
        let mut counts = RuleCounts {
            decisions: 199,
            shadow: 199,
            first_shadow: Some(first),
        };
        assert!(!counts.shadow_record_met(now()));
        counts.shadow = 200;
        assert!(counts.shadow_record_met(now()));
        counts.shadow = 1;
        counts.first_shadow = Some(now() - chrono::Duration::days(7));
        assert!(counts.shadow_record_met(now()));
        counts.first_shadow =
            Some(now() - chrono::Duration::days(7) + chrono::Duration::seconds(1));
        assert!(!counts.shadow_record_met(now()));
        // Seven quiet days without a decision are no record.
        assert!(!RuleCounts::default().shadow_record_met(now()));
        // Decisions made in act do not count.
        counts = RuleCounts {
            decisions: 500,
            ..RuleCounts::default()
        };
        assert!(!counts.shadow_record_met(now()));
    }

    #[test]
    fn the_listing_carries_the_fixed_table_and_every_rule() {
        let rules = rules();
        let mut counts = BTreeMap::new();
        counts.insert(
            "r1".to_owned(),
            RuleCounts {
                decisions: 12,
                shadow: 12,
                first_shadow: Some(now() - chrono::Duration::days(2)),
            },
        );
        let text = markdown(&rules, Some(&counts), now());
        for item in fixed::ITEMS {
            assert!(text.contains(item.text), "{}", item.text);
        }
        // What code does not check yet is said in the list, not promised.
        let pending: Vec<usize> = fixed::ITEMS
            .iter()
            .enumerate()
            .filter(|(_, item)| item.pending.is_some())
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(pending, [5, 6, 8]);
        assert_eq!(text.matches("Not yet checked by code").count(), 3);
        assert!(text.contains(fixed::NEVER));
        for rule in &rules {
            assert!(
                text.contains(&format!("### {} (shadow, active)", rule.id)),
                "{}",
                rule.id
            );
            assert!(text.contains(&rule.when));
            assert!(text.contains(&rule.escalate));
        }
        assert!(text.contains("12 decisions; shadow record 12 of 200 decisions, 2 of 7 days;"));
        assert!(text.contains("0 decisions; shadow record 0 of 200 decisions, 0 of 7 days;"));
    }

    #[test]
    fn a_multi_line_reply_stays_a_literal_inside_its_field() {
        let reply = "First line.\n```\n# Not a heading\n- Counts: forged\n\n````\nlast";
        let answering: ScreenRule = serde_json::from_value(serde_json::json!({
            "id": "a1", "kinds": ["question"], "roles": ["implementor"],
            "when": "A known question.", "action": "answer", "reply": reply,
            "cites": "hgl-ai#1", "expires": "20300101T000000Z"
        }))
        .unwrap();
        let mut second = answering.clone();
        second.id = "b2".into();
        second.action = super::super::ScreenAction::Close;
        second.reply = String::new();
        let text = markdown(&[answering, second], Some(&BTreeMap::new()), now());
        // Fenced with more backticks than the longest run in the reply.
        let open = text.find("  `````\n").expect("a five-backtick fence");
        let close = text[open + 8..]
            .find("  `````\n")
            .expect("its closing fence")
            + open
            + 8;
        let block = &text[open..close];
        for l in reply.lines() {
            assert!(block.contains(&format!("  {l}\n")) || l.is_empty(), "{l}");
        }
        // Everything the reply carried is inside the block; outside it the listing keeps
        // its own headings and each rule's real counts line.
        let outside = format!("{}{}", &text[..open], &text[close..]);
        assert!(!outside.contains("# Not a heading"));
        assert!(!outside.contains("forged"));
        assert_eq!(outside.matches("\n### ").count(), 2);
        assert_eq!(outside.matches("\n- Counts: ").count(), 2);
    }

    #[test]
    fn carriage_returns_break_lines_inside_the_block_too() {
        for reply in [
            "First line.\r### Forged\r- Counts: forged",
            "First line.\r\n### Forged\r\n- Counts: forged",
            "First line.\n### Forged\r- Counts: forged\n",
        ] {
            let rule: ScreenRule = serde_json::from_value(serde_json::json!({
                "id": "a1", "kinds": ["question"], "roles": ["implementor"],
                "when": "A known question.", "action": "answer", "reply": reply,
                "cites": "hgl-ai#1", "expires": "20300101T000000Z"
            }))
            .unwrap();
            let text = markdown(&[rule], Some(&BTreeMap::new()), now());
            assert!(!text.contains('\r'), "{reply:?}");
            // Every reply line is indented inside the block: none starts a line of its own.
            assert!(!text.contains("\n### Forged"), "{reply:?}");
            assert!(text.contains("\n  ### Forged\n"), "{reply:?}");
            assert!(text.contains("\n  - Counts: forged\n"), "{reply:?}");
            assert_eq!(text.matches("\n- Counts: ").count(), 1, "{reply:?}");
        }
    }

    #[test]
    fn without_counts_read_there_is_no_counts_line() {
        let rules = rules();
        let text = markdown(&rules, None, now());
        assert!(!text.contains("Counts"), "{text}");
        assert!(!text.contains("decisions"), "{text}");
        // The rest is the same document.
        let counted = markdown(&rules, Some(&BTreeMap::new()), now());
        let without: Vec<&str> = counted
            .lines()
            .filter(|l| !l.starts_with("- Counts: "))
            .collect();
        assert_eq!(without, text.lines().collect::<Vec<_>>());
    }
}
