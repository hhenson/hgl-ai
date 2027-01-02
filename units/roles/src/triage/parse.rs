//! Pure parsers for triage's mechanical rules:
//! - bundle member lists (`- #N`, `### #N`, `Add #N ... member`),
//! - structured `Waits for:` dependency lines,
//! - pull-request / bundle omission notes after a bundle lands.
use super::memory::WaitsKind;
use regex::Regex;
use std::{collections::BTreeSet, sync::OnceLock};

/// One piece of text on an issue or pull request (its body or a comment).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueText {
    /// Comment id, or `None` for the issue's own body.
    pub comment: Option<u64>,
    pub by: Option<String>,
    pub at: Option<String>,
    pub text: String,
}

/// Outcome of checking whether a landed bundle's pull request left any members out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OmissionCheck {
    /// No member was mentioned as omitted or left out.
    None,
    /// Only these specific member numbers were mentioned as omitted.
    Specific(BTreeSet<u64>),
    /// Omission wording appeared without naming specific member numbers.
    Unclear(String),
}

/// Extract member issue numbers listed in a bundle issue's body and comments.
///
/// Recognizes the formats used by triage across the farm:
/// - bullet items starting with `- #N`, `* #N`, `- <repo>#N`
/// - section headings starting with `## #N`, `### #N`, `#### #N`
/// - explicit add-member lines (`Add #N as ... member`, `Added member ... #N`)
///
/// Never returns `bundle_number` itself, and ignores `PR #N` references.
pub fn bundle_members(repo: &str, bundle_number: u64, texts: &[IssueText]) -> BTreeSet<u64> {
    static BULLET: OnceLock<Regex> = OnceLock::new();
    static HEADING: OnceLock<Regex> = OnceLock::new();
    static REF: OnceLock<Regex> = OnceLock::new();
    let bullet = BULLET.get_or_init(|| {
        Regex::new(
            r"^\s*[-*•]\s+(?:\*\*)?(?:([A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}))?#([1-9][0-9]*)(?:\*\*)?(?:\s|$|[—–\-·:,)])",
        )
        .unwrap()
    });
    let heading = HEADING.get_or_init(|| {
        Regex::new(
            r"^\s*#{2,4}\s+(?:\*\*)?(?:([A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}))?#([1-9][0-9]*)(?:\*\*)?(?:\s|$|[—–\-·:,)])",
        )
        .unwrap()
    });
    let any_ref = REF.get_or_init(|| {
        Regex::new(r"(?i)(?:PR\s+)?(?:([A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}))?#([1-9][0-9]*)").unwrap()
    });

    let mut members = BTreeSet::new();
    let mut push = |found_repo: Option<&str>, num: &str| {
        if found_repo.is_some_and(|r| r != repo) {
            return;
        }
        if let Ok(n) = num.parse::<u64>()
            && n != bundle_number
        {
            members.insert(n);
        }
    };

    for piece in texts {
        for raw in piece.text.lines() {
            let line = raw.trim_end_matches('\r');
            if let Some(caps) = bullet.captures(line).or_else(|| heading.captures(line)) {
                push(caps.get(1).map(|m| m.as_str()), &caps[2]);
                continue;
            }
            let lower = line.trim_start().to_ascii_lowercase();
            if (lower.starts_with("add ") || lower.starts_with("added "))
                && lower.contains("member")
                && !lower.contains("no additional member")
                && !lower.contains("no new member")
            {
                for caps in any_ref.captures_iter(line) {
                    let whole = caps.get(0).map_or("", |m| m.as_str());
                    if whole.to_ascii_lowercase().starts_with("pr ") {
                        continue;
                    }
                    push(caps.get(1).map(|m| m.as_str()), &caps[2]);
                }
            }
        }
    }
    members
}

/// Parse `Waits for:` dependency lines on an open blocked issue.
///
/// Returns `WaitsKind::Structured` with the full set of `(repo, number)` dependencies only
/// when at least one `Waits for:` line is present, every `Waits for:` line consists solely
/// of issue references, and no later comment introduces an unparsed block reason.
/// Any prose condition returns `WaitsKind::Ambiguous` so code leaves it for judgement.
pub fn waits_for(
    repo: &str,
    issue_number: u64,
    texts: &[IssueText],
) -> (WaitsKind, BTreeSet<(String, u64)>) {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:[-*]\s+)?(?:\*\*)?waits\s+for(?:\*\*)?\s*:?\s*(?:\*\*)?\s*(.+?)\s*$",
        )
        .unwrap()
    });
    let token = TOKEN.get_or_init(|| {
        Regex::new(r"^(?:([A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}))?#([1-9][0-9]*)$").unwrap()
    });

    let mut deps = BTreeSet::new();
    let mut found_any = false;
    let mut last_wait_piece = None;

    for (idx, piece) in texts.iter().enumerate() {
        let mut piece_had_wait = false;
        for raw in piece.text.lines() {
            let line = raw.trim_end_matches('\r');
            let Some(caps) = prefix.captures(line) else {
                continue;
            };
            found_any = true;
            piece_had_wait = true;
            let rest = caps[1].trim().trim_end_matches('.').trim();
            if rest.is_empty() {
                return (WaitsKind::Ambiguous, BTreeSet::new());
            }
            let mut line_deps = 0usize;
            for part in rest.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '&')) {
                let part = part.trim().trim_matches('*').trim_end_matches('.');
                if part.is_empty() || part.eq_ignore_ascii_case("and") {
                    continue;
                }
                let Some(rcaps) = token.captures(part) else {
                    return (WaitsKind::Ambiguous, BTreeSet::new());
                };
                let dep_repo = rcaps.get(1).map_or(repo, |m| m.as_str()).to_owned();
                let Ok(dep_num) = rcaps[2].parse::<u64>() else {
                    return (WaitsKind::Ambiguous, BTreeSet::new());
                };
                if dep_repo == repo && dep_num == issue_number {
                    return (WaitsKind::Ambiguous, BTreeSet::new());
                }
                deps.insert((dep_repo, dep_num));
                line_deps += 1;
            }
            if line_deps == 0 {
                return (WaitsKind::Ambiguous, BTreeSet::new());
            }
        }
        if piece_had_wait {
            last_wait_piece = Some(idx);
        } else if last_wait_piece.is_some() {
            // If a later comment (not our own automatic unblock comment) re-asserts a prose
            // block reason, treat as ambiguous rather than auto-unblocking.
            let trimmed = piece.text.trim();
            let lower = trimmed.to_ascii_lowercase();
            if !lower.starts_with("unblocked automatically:")
                && (lower.contains("blocked:")
                    || lower.contains("blocked on ")
                    || lower.contains("still blocked"))
            {
                return (WaitsKind::Ambiguous, BTreeSet::new());
            }
        }
    }

    if !found_any {
        (WaitsKind::None, BTreeSet::new())
    } else {
        (WaitsKind::Structured, deps)
    }
}

/// Inspect a landed bundle's PR texts and bundle comments to see whether any member was left out.
pub fn pr_omissions(
    repo: &str,
    bundle_members: &BTreeSet<u64>,
    pr_texts: &[IssueText],
    bundle_comments: &[IssueText],
) -> OmissionCheck {
    static ANY_REF: OnceLock<Regex> = OnceLock::new();
    let any_ref = ANY_REF.get_or_init(|| {
        Regex::new(r"(?:([A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}))?#([1-9][0-9]*)").unwrap()
    });

    const OMISSION_CUES: [&str; 16] = [
        "left out",
        "leave out",
        "leaving out",
        "omitted",
        "omitting",
        "deferred",
        "kept open",
        "keep open",
        "stays open",
        "stay open",
        "not included",
        "not covered",
        "not addressed",
        "skipped",
        "unresolved",
        "still open",
    ];
    const NEGATIONS: [&str; 11] = [
        "no member",
        "no members",
        "none omitted",
        "none left out",
        "nothing left out",
        "nothing omitted",
        "omitted: none",
        "omitted members: none",
        "left out: none",
        "no omissions",
        "without omitting",
    ];
    const BOILERPLATE: [&str; 6] = [
        "list any omitted",
        "list omitted",
        "which members are left out",
        "leave a harder member open",
        "leave harder",
        "list a left-out member",
    ];

    let mut specific = BTreeSet::new();
    let mut unclear: Option<String> = None;

    let relevant = pr_texts
        .iter()
        .chain(bundle_comments.iter().filter(|c| c.comment.is_some()));

    for piece in relevant {
        if piece.text.contains("<!-- forge-receipt-")
            || piece.text.contains("<!-- forge-landed-")
            || piece.text.trim_start().starts_with("From the operator")
        {
            continue;
        }
        for raw in piece.text.lines() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            if BOILERPLATE.iter().any(|b| lower.contains(b)) {
                continue;
            }
            if !OMISSION_CUES.iter().any(|cue| lower.contains(cue)) {
                continue;
            }
            if NEGATIONS.iter().any(|neg| lower.contains(neg)) {
                continue;
            }
            let mut line_members = BTreeSet::new();
            for caps in any_ref.captures_iter(line) {
                if caps.get(1).is_some_and(|m| m.as_str() != repo) {
                    continue;
                }
                if let Ok(n) = caps[2].parse::<u64>()
                    && bundle_members.contains(&n)
                {
                    line_members.insert(n);
                }
            }
            if line_members.is_empty() {
                if unclear.is_none() {
                    unclear = Some(crate::redact::single_line(line, 200));
                }
            } else {
                specific.extend(line_members);
            }
        }
    }

    if let Some(excerpt) = unclear {
        OmissionCheck::Unclear(excerpt)
    } else if specific.is_empty() {
        OmissionCheck::None
    } else {
        OmissionCheck::Specific(specific)
    }
}

/// Convert an RFC 3339 UTC timestamp (e.g. `2027-01-02T05:19:02Z` or with fractional seconds)
/// into a compact stamp (`20270102T051902Z`), or return an already-compact stamp unchanged.
pub fn compact_stamp(raw: &str) -> Option<String> {
    let b = raw.as_bytes();
    if b.len() == 16
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'Z'
    {
        return Some(raw.to_owned());
    }
    // YYYY-MM-DDTHH:MM:SS[.frac]Z
    let trimmed = raw.strip_suffix('Z')?;
    let main = trimmed.split('.').next()?;
    let mb = main.as_bytes();
    if mb.len() != 19
        || mb[4] != b'-'
        || mb[7] != b'-'
        || mb[10] != b'T'
        || mb[13] != b':'
        || mb[16] != b':'
    {
        return None;
    }
    let digits = [
        &main[0..4],
        &main[5..7],
        &main[8..10],
        &main[11..13],
        &main[14..16],
        &main[17..19],
    ];
    if !digits
        .iter()
        .all(|part| part.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    Some(format!(
        "{}{}{}T{}{}{}Z",
        digits[0], digits[1], digits[2], digits[3], digits[4], digits[5]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(text: &str) -> IssueText {
        IssueText {
            comment: None,
            by: Some("v3-forge".into()),
            at: Some("20270102T010000Z".into()),
            text: text.into(),
        }
    }

    fn comment(id: u64, text: &str) -> IssueText {
        IssueText {
            comment: Some(id),
            by: Some("v3-forge".into()),
            at: Some("20270102T020000Z".into()),
            text: text.into(),
        }
    }

    #[test]
    fn parses_real_bundle_member_formats_and_ignores_non_members() {
        let texts = vec![
            body(
                "Waits for: hgl-ai#8521, hgl-ai#8610\n\n\
                 One author, one PR.\n\
                 - #8367 — README.md:1569 still says Roles refuses it.\n\
                 - hgl-ai#8624 — cmd.roles.run-build.v1 omits --at.\n\
                 - other-repo#9999 — should be ignored.\n\
                 ### #6121 · v3 design: workflow 3\n\
                 - #8655 — self reference ignored.\n",
            ),
            comment(
                1,
                "One more correction from #8675 point 12 only. Keep #8675 itself with Kit.",
            ),
            comment(2, "Add #8529 as a P3 documentation member."),
            comment(3, "Added member, P3:\n\n- #8835 — contracts/README.md\n"),
            comment(4, "No additional member or dependency. See PR #8663."),
        ];
        let got = bundle_members("hgl-ai", 8655, &texts);
        assert_eq!(got, BTreeSet::from([6121, 8367, 8529, 8624, 8835]));
    }

    #[test]
    fn parses_structured_waits_for_and_rejects_prose() {
        let (kind, deps) = waits_for(
            "hgl-ai",
            8655,
            &[body(
                "Waits for: hgl-ai#8521, hgl-ai#8610, #8621.\n\nScope.",
            )],
        );
        assert_eq!(kind, WaitsKind::Structured);
        assert_eq!(
            deps,
            BTreeSet::from([
                ("hgl-ai".into(), 8521),
                ("hgl-ai".into(), 8610),
                ("hgl-ai".into(), 8621),
            ])
        );

        let (kind, deps) = waits_for(
            "hgl-ai",
            8745,
            &[
                body("Details."),
                comment(10, "**Waits for:** hgl-ai#8743 and other#12"),
            ],
        );
        assert_eq!(kind, WaitsKind::Structured);
        assert_eq!(
            deps,
            BTreeSet::from([("hgl-ai".into(), 8743), ("other".into(), 12)])
        );

        // Prose conditions stay Ambiguous so code never auto-unblocks them.
        for prose in [
            "**Waits for:** pieces 2 and 6.",
            "**Waits for:** the builder serves the request, #8726 and #8781.",
            "**Waits for:** hgl-ai#8019 (hgl-ai#8275), as the card lacks doc.lander.held.",
            "Waits for: hgl-ai#8655", // self-reference
        ] {
            let (kind, deps) = waits_for("hgl-ai", 8655, &[body(prose)]);
            assert_eq!(kind, WaitsKind::Ambiguous, "{prose}");
            assert!(deps.is_empty());
        }

        // A later comment adding a prose block makes it Ambiguous.
        let (kind, _) = waits_for(
            "hgl-ai",
            100,
            &[
                body("Waits for: #99"),
                comment(20, "Blocked: waiting for operator check"),
            ],
        );
        assert_eq!(kind, WaitsKind::Ambiguous);

        // No Waits for line -> None.
        let (kind, deps) = waits_for("hgl-ai", 100, &[body("Plain issue.")]);
        assert_eq!(kind, WaitsKind::None);
        assert!(deps.is_empty());
    }

    #[test]
    fn detects_pr_omissions_while_ignoring_receipts_and_negations() {
        let members = BTreeSet::from([8601, 8488]);
        let clean_pr = vec![
            body("Closes #8606"),
            comment(
                1,
                "Review receipt: **clean**\nStill open P3 follow-up.\n<!-- forge-receipt-abc -->",
            ),
            comment(2, "All done. No members left out."),
            comment(3, "Landed on `main`.\n<!-- forge-landed-123 -->"),
        ];
        assert_eq!(
            pr_omissions("hgl-ai", &members, &clean_pr, &[]),
            OmissionCheck::None
        );

        let specific_pr = vec![body(
            "Closes #8606\n\nLeft out #8488 because it needs a separate contract.",
        )];
        assert_eq!(
            pr_omissions("hgl-ai", &members, &specific_pr, &[]),
            OmissionCheck::Specific(BTreeSet::from([8488]))
        );

        let unclear_pr = vec![body("Closes #8606\n\nOne member was left out for later.")];
        assert!(matches!(
            pr_omissions("hgl-ai", &members, &unclear_pr, &[]),
            OmissionCheck::Unclear(_)
        ));
    }
}
