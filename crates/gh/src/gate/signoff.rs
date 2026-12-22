use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Family, ReceiptKind, Verdict};

use super::{Facts, SeenReceipt, carry, moved_in, read_receipts, unresolved_threads};
use crate::forge::{Forge, LandingTarget, PullReview};
use crate::{GateRules, Result, Settings, merge, state};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Signoff {
    Missing,
    Unverified(String),
    Owner,
    Architect(BTreeSet<Family>),
}

impl Signoff {
    pub(super) fn add_families(&self, authors: &mut Vec<Family>) {
        // Signers add review exclusions only after the implementation family is known.
        // An empty set must stay empty for both receipt_check and carry_verdicts.
        if !authors.is_empty()
            && let Self::Architect(signers) = self
        {
            authors.extend(signers);
            authors.sort();
            authors.dedup();
        }
    }
}

pub(super) async fn files(
    forge: &impl Forge,
    s: &Settings,
    repo: &str,
    main: &str,
    head: &str,
) -> Result<Vec<crate::forge::ChangedPath>> {
    let auth = crate::forge::fetch_auth(forge.git_read_token(), s, repo)?;
    read_changes(&s.clone_url_for(repo), main, head, auth.git_read()).await
}

/// Observe the live decision on each side of receipt publication. A later Forgejo read
/// cannot distinguish silent supersession from a deleted rejection.
pub async fn receipt_owner_approval(
    forge: &impl Forge,
    s: &Settings,
    note: &hgl_ai_proto::Note,
) -> Option<(u64, i64)> {
    let repo = note.repo.as_deref()?;
    let receipt = state::bound_receipt(s.owner_for(repo), note, false)?;
    if receipt.kind != ReceiptKind::Review
        || receipt.verdict != Verdict::Clean
        || note.receipt_checkout.as_ref()?.main != receipt.main
        || !s.gate_rules(repo).owner_bar
        || s.github_serves(repo)
    {
        return None;
    }
    let target = LandingTarget::new(s, repo, receipt.pr, &receipt.head).ok()?;
    let review = forge.latest_owner_review(&target).await.ok()??;
    merge::approved(&review, &target).then_some((review.id, review.updated_at?))
}

#[derive(Default)]
pub(super) struct ReviewExclusions {
    pub current: Vec<Family>,
    pub ineligible: BTreeSet<u64>,
}

pub(super) struct Answer<'a> {
    pub seq: u64,
    pub owner_approval: Option<u64>,
    pub family: Family,
    pub main: &'a str,
    pub published_at: Option<i64>,
}

// Forge timestamps may have only second precision. An ambiguous timestamp
// cannot establish that approval displaced a carried sign-off in time.
fn approved_before(
    reviews: &[PullReview],
    target: &LandingTarget,
    published_at: Option<i64>,
    observed: Option<u64>,
) -> bool {
    let Some(cutoff) = published_at else {
        return false;
    };
    // Review IDs can be allocated when a draft opens. Order historical
    // decisions by publication, independently of the current gate's order.
    let mut approved = None;
    let mut blocked = None;
    for review in reviews {
        let published = review.publication_second();
        if merge::approved_at(review, target, cutoff, observed) {
            // A repeat with uncertain timing cannot invalidate a proven approval.
            approved = approved.max(published.filter(|at| *at < cutoff));
        } else {
            let Some(at) = published else {
                return false;
            };
            if at <= cutoff {
                blocked = blocked.max(Some(at));
            }
        }
    }
    approved > blocked
}

/// GPT routing uses the same path requirement and exact or carried signers
/// as the landing gate. Missing approval remains a separate landing check.
pub(super) async fn review_exclusions<'a>(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    (number, head): (u64, &str),
    main: &'a str,
    answers: impl Iterator<Item = Answer<'a>> + Send,
) -> Result<ReviewExclusions> {
    let rules = s.gate_rules(repo);
    let pr = forge.fetch_pr(repo, number).await?;
    if pr.head != head {
        return Err(crate::Error::Invalid(
            "head moved while reading review exclusions".into(),
        ));
    }
    let signoffs = read_signoffs(bus, s, repo, number).await?;
    let mut result = ReviewExclusions::default();
    if signoffs.is_empty() {
        return Ok(result);
    }
    let mut facts = Facts {
        pr,
        ..Facts::default()
    };
    let mut owners = None;
    let mut required = BTreeMap::new();
    let mut carried = BTreeMap::new();
    // Current coverage and each historical resolution have different cutoffs
    // on two independent records. Reuse Git proofs only at the same main
    // and prefix of architect sign-offs.
    for answer in std::iter::once(None).chain(answers.map(Some)) {
        let (tip, end) = match &answer {
            None => (main, signoffs.len()),
            Some(a) => (a.main, signoffs.partition_point(|r| r.source_seq < a.seq)),
        };
        let prefix = &signoffs[..end];
        if end == 0
            || answer
                .as_ref()
                .is_some_and(|a| !prefix.iter().any(|r| r.receipt.family == a.family))
        {
            continue;
        }
        if !rules.signoff_paths.is_empty() {
            if let Entry::Vacant(entry) = required.entry(tip) {
                let changes = Box::pin(files(forge, s, repo, tip, head)).await;
                entry.insert(
                    needed(
                        true,
                        &rules.signoff_paths,
                        changes.as_deref().map_err(|_| "unreadable"),
                    )
                    .required(),
                );
            }
            if !required[tip] {
                continue;
            }
        }
        let exact = signers_at(prefix, head);
        let decision = if !exact.is_empty() {
            Signoff::Architect(exact)
        } else {
            let target = LandingTarget::new(s, repo, number, head)?;
            let reviews = match &mut owners {
                Some(reviews) => reviews,
                None => owners.insert(forge.owner_reviews(&target, true).await?),
            };
            let approved = match &answer {
                None => reviews.first().is_some_and(|r| merge::approved(r, &target)),
                Some(a) => approved_before(reviews, &target, a.published_at, a.owner_approval),
            };
            if approved {
                continue;
            }
            if let Entry::Vacant(entry) = carried.entry((tip, end)) {
                facts.main = Some(tip.to_owned());
                entry
                    .insert(Box::pin(carry_signoff(forge, s, repo, &facts, &rules, prefix)).await?);
            }
            carried[&(tip, end)].clone()
        };
        match (answer, decision) {
            (None, Signoff::Architect(signers)) => result.current.extend(signers),
            (Some(a), Signoff::Architect(signers)) if signers.contains(&a.family) => {
                result.ineligible.insert(a.seq);
            }
            (Some(a), Signoff::Unverified(_)) => {
                result.ineligible.insert(a.seq);
            }
            _ => {}
        }
    }
    Ok(result)
}

async fn read_signoffs(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    number: u64,
) -> Result<Vec<SeenReceipt>> {
    let hosts = bus.hosts().await?;
    read_receipts(bus, s, |_, r| {
        r.kind == ReceiptKind::Signoff
            && r.repo == repo
            && r.pr == number
            && state::architect_family_matches(&hosts, r)
    })
    .await
}

pub(super) async fn check<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    f: &Facts,
    rules: &GateRules,
) -> Result<Signoff> {
    let signoffs = match bus {
        Some(bus) => Box::pin(read_signoffs(bus, s, repo, f.pr.number)).await?,
        None => Vec::new(),
    };
    let pr = &f.pr;
    let families = signers_at(&signoffs, &pr.head);
    if !families.is_empty() {
        return Ok(Signoff::Architect(families));
    }

    let target = LandingTarget::new(s, repo, pr.number, &pr.head)?;
    if merge::owner_signoff(forge, &target).await? {
        return Ok(Signoff::Owner);
    }
    if signoffs.is_empty() {
        return Ok(Signoff::Missing);
    }
    Box::pin(carry_signoff(forge, s, repo, f, rules, &signoffs)).await
}

async fn carry_signoff(
    forge: &impl Forge,
    s: &Settings,
    repo: &str,
    f: &Facts,
    rules: &GateRules,
    signoffs: &[SeenReceipt],
) -> Result<Signoff> {
    let pr = &f.pr;
    let parent_count = match &f.parents {
        Some(parents) => parents.len(),
        None => forge.commit_parents(repo, &pr.head).await?.len(),
    };
    if parent_count != 2 {
        return Ok(Signoff::Missing);
    }

    let main = f.main.as_deref().expect("the gate read main");
    let verdicts: BTreeMap<_, _> = signoffs
        .iter()
        .map(|r| (r.receipt.head.as_str(), Verdict::Clean))
        .collect();
    let chain = carry::from_remote(
        &s.clone_url_for(repo),
        &pr.head,
        &[main],
        &verdicts,
        forge.git_read_token(),
        carry::Policy::Signoff,
    )
    .await;
    let chain = match chain {
        Ok(Some(chain)) => chain,
        Ok(None) => return Ok(Signoff::Missing),
        Err(e) => return Ok(Signoff::Unverified(e)),
    };
    let Some(signed) = chain.last() else {
        return Ok(Signoff::Missing);
    };
    let read_threads;
    let threads = match &f.threads {
        Some(threads) => threads,
        None => {
            read_threads =
                unresolved_threads(&forge.review_threads(repo, pr.number).await?, &s.review_bot);
            &read_threads
        }
    };
    if chain.iter().any(|commit| threads.bot_at(commit) != 0) {
        return Ok(Signoff::Missing);
    }
    if repo != super::RECEIPT_CARRY_REPO {
        let (mine, theirs) =
            super::update_files((forge, &Default::default()), repo, signed, main).await?;
        if moved_in(&mine, &theirs, &rules.global_paths).is_some() {
            return Ok(Signoff::Missing);
        }
    }
    Ok(Signoff::Architect(signers_at(signoffs, signed)))
}

fn signers_at(signoffs: &[SeenReceipt], head: &str) -> BTreeSet<Family> {
    signoffs
        .iter()
        .filter(|r| r.receipt.head == head)
        .map(|r| r.receipt.family)
        .collect()
}

/// Whether a pull request needs the architect's sign-off. Owner ruling 2026-12-11 (operator's
/// note 66308 on hgl-ai#1751): under the owner bar, a repository with `signoff_paths` needs it
/// only for a pull request that changes a file under one of them, by its old or its new name,
/// against its merge base with `main`. The gate and `land check` both ask [`needed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignoffNeed {
    /// The repository is not under the owner bar.
    Off,
    /// `owner_bar` with no `signoff_paths`: every pull request.
    Every,
    /// This changed file (its old or new name) is under this prefix.
    Path { file: String, prefix: String },
    /// No changed file is under a prefix.
    NotNeeded,
    /// The changed files were not read whole: why. Never "not needed".
    Unknown(String),
}

impl SignoffNeed {
    /// Whether a landing waits for the sign-off. An unread file list does.
    pub fn required(&self) -> bool {
        matches!(self, Self::Every | Self::Path { .. } | Self::Unknown(_))
    }
}

/// [`SignoffNeed`] for `rules` over the pull request's changed files at its exact head.
pub fn needed(
    owner_bar: bool,
    prefixes: &[String],
    files: std::result::Result<&[crate::forge::ChangedPath], &str>,
) -> SignoffNeed {
    if !owner_bar {
        return SignoffNeed::Off;
    }
    if prefixes.is_empty() {
        return SignoffNeed::Every;
    }
    let files = match files {
        Ok(files) => files,
        Err(why) => return SignoffNeed::Unknown(why.to_owned()),
    };
    for change in files {
        let names = std::iter::once(change.path.as_str()).chain(change.previous_path.as_deref());
        for name in names {
            if let Some(prefix) = prefixes.iter().find(|p| name.starts_with(p.as_str())) {
                return SignoffNeed::Path {
                    file: name.to_owned(),
                    prefix: prefix.clone(),
                };
            }
        }
    }
    SignoffNeed::NotNeeded
}

/// The files `head` changes against its merge base with `main`, from a fresh fetch of both:
/// complete, with each rename's old name, or an error. No forge page limit applies.
pub(crate) async fn read_changes(
    url: &str,
    main: &str,
    head: &str,
    auth: crate::land::history::GitRead<'_>,
) -> Result<Vec<crate::forge::ChangedPath>> {
    let scratch = crate::land::history::fetch_commits_as(url, &[main, head], auth).await?;
    changes_in(scratch.path(), main, head).await
}

/// [`read_changes`] in a scratch repository that already holds both commits.
pub(crate) async fn changes_in(
    git: &std::path::Path,
    main: &str,
    head: &str,
) -> Result<Vec<crate::forge::ChangedPath>> {
    use crate::land::history::run;
    let invalid = |what: &str| crate::Error::Invalid(what.into());
    let base = run(git, &["merge-base", main, head], Some(head)).await?;
    if !base.status.success() {
        return Err(invalid("git merge-base found no merge base with main"));
    }
    let base = String::from_utf8(base.stdout)
        .map_err(|_| invalid("git merge-base gave invalid output"))?;
    let base = base.trim();
    hgl_ai_proto::check_head(base).map_err(|_| invalid("git merge-base gave invalid output"))?;
    let diff = run(
        git,
        &[
            "diff",
            "--name-status",
            "-z",
            "-M",
            "--no-ext-diff",
            "--no-textconv",
            base,
            head,
            "--",
        ],
        Some(head),
    )
    .await?;
    if !diff.status.success() {
        return Err(invalid("git diff failed"));
    }
    parse_name_status(&diff.stdout).ok_or_else(|| invalid("git diff gave invalid output"))
}

/// `git diff --name-status -z` output: `STATUS NUL PATH NUL`, or for a rename or copy
/// `STATUS NUL OLD NUL NEW NUL`.
pub(crate) fn parse_name_status(out: &[u8]) -> Option<Vec<crate::forge::ChangedPath>> {
    let mut fields = out.split(|&b| b == 0);
    let mut changes = Vec::new();
    loop {
        let status = match fields.next() {
            None | Some([]) => break,
            Some(s) => std::str::from_utf8(s).ok()?,
        };
        let mut path = || {
            fields
                .next()
                .filter(|p| !p.is_empty())
                .and_then(|p| std::str::from_utf8(p).ok())
                .map(str::to_owned)
        };
        let (status, previous_path, path) = match status.as_bytes().first()? {
            b'R' => ("renamed", path(), path()?),
            b'C' => ("copied", path(), path()?),
            b'A' => ("added", None, path()?),
            b'D' => ("removed", None, path()?),
            b'M' => ("modified", None, path()?),
            b'T' => ("changed", None, path()?),
            _ => return None,
        };
        if matches!(status, "renamed" | "copied") && previous_path.is_none() {
            return None;
        }
        changes.push(crate::forge::ChangedPath {
            path,
            previous_path,
            status: status.into(),
        });
    }
    Some(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::ChangedPath;

    #[test]
    fn owner_history_needs_a_decisive_review_strictly_before_publication() {
        use crate::forge::ReviewState;
        let approval = PullReview {
            id: 1,
            updated_at: Some(1),
            dismissal: None,
            published_at: Some("1970-01-01T01:00:01+01:00".into()),
            author: "o".into(),
            state: ReviewState::Approved,
            commit: Some("a".repeat(40)),
            body: String::new(),
        };
        let target = LandingTarget::from_full("o/r", 7, &"a".repeat(40)).unwrap();
        let mut reviews = vec![approval.clone()];
        assert!(approved_before(&reviews, &target, Some(2), None));
        assert!(!approved_before(&reviews, &target, Some(1), None));
        assert!(!approved_before(&reviews, &target, None, None));
        reviews.insert(
            0,
            PullReview {
                id: 2,
                state: ReviewState::ChangesRequested,
                published_at: Some("1970-01-01T00:00:03Z".into()),
                ..approval
            },
        );
        assert!(approved_before(&reviews, &target, Some(2), None));
        assert!(!approved_before(&reviews, &target, Some(3), None));
        assert!(!approved_before(&reviews, &target, Some(4), None));
        // The review with the lower ID was drafted first. Its later
        // publication decides, and conflicting same-second events do not.
        reviews[1].published_at = Some("1970-01-01T00:00:03Z".into());
        assert!(!approved_before(&reviews, &target, Some(5), None));
        reviews[1].published_at = Some("1970-01-01T00:00:04Z".into());
        assert!(approved_before(&reviews, &target, Some(5), None));
        reviews[1].published_at = Some("1970-01-01T00:00:01Z".into());
        reviews[0].state = ReviewState::Approved;
        assert!(approved_before(&reviews, &target, Some(3), None));
        reviews[0].commit = Some("b".repeat(40));
        assert!(!approved_before(&reviews, &target, Some(3), None));
        for unknown in [None, Some("bad".into())] {
            reviews[0].published_at = unknown;
            assert!(!approved_before(&reviews, &target, Some(4), None));
        }
    }

    #[test]
    fn owner_history_ends_at_first_dismissal_even_after_restoration() {
        use crate::forge::{ReviewDismissal, ReviewState};
        let target = LandingTarget::from_full("o/r", 7, &"a".repeat(40)).unwrap();
        for state in [ReviewState::Approved, ReviewState::Dismissed] {
            let mut history = [PullReview {
                id: 1,
                updated_at: Some(4),
                published_at: Some("1970-01-01T00:00:01Z".into()),
                author: target.owner.clone(),
                state,
                dismissal: Some(ReviewDismissal {
                    decision: ReviewState::Approved,
                    first_at: Some(3),
                }),
                commit: Some(target.head.clone()),
                body: String::new(),
            }];
            assert_eq!(
                merge::approved(&history[0], &target),
                state == ReviewState::Approved
            );
            assert!(approved_before(&history, &target, Some(2), Some(1)));
            assert!(!approved_before(&history, &target, Some(3), Some(1)));
            assert!(!approved_before(&history, &target, Some(4), Some(1)));
            history[0].dismissal.as_mut().unwrap().first_at = None;
            assert!(!approved_before(&history, &target, Some(2), None));
            assert!(!approved_before(&history, &target, Some(2), Some(2)));
        }
    }

    fn change(path: &str, previous: Option<&str>) -> ChangedPath {
        ChangedPath {
            path: path.into(),
            previous_path: previous.map(str::to_owned),
            status: if previous.is_some() {
                "renamed"
            } else {
                "modified"
            }
            .into(),
        }
    }

    fn core() -> Vec<String> {
        vec!["spec/".into(), "hgl/".into()]
    }

    /// Owner ruling 2026-12-11 (hgl-ai#1751): the sign-off keys on the diff's paths.
    #[test]
    fn the_sign_off_keys_on_old_and_new_paths_and_an_unread_list_needs_it() {
        assert_eq!(needed(false, &core(), Ok(&[])), SignoffNeed::Off);
        assert_eq!(needed(true, &[], Err("not read")), SignoffNeed::Every);
        let tests_only = [change("tests/a.hgl", None), change("scripts/x.sh", None)];
        assert_eq!(
            needed(true, &core(), Ok(&tests_only)),
            SignoffNeed::NotNeeded
        );
        assert!(!SignoffNeed::NotNeeded.required());
        let rule = [change("tests/a.hgl", None), change("hgl/std/a.hgl", None)];
        assert_eq!(
            needed(true, &core(), Ok(&rule)),
            SignoffNeed::Path {
                file: "hgl/std/a.hgl".into(),
                prefix: "hgl/".into()
            }
        );
        let moved_out = [change("tests/old_rule.md", Some("spec/old_rule.md"))];
        let need = needed(true, &core(), Ok(&moved_out));
        assert_eq!(
            need,
            SignoffNeed::Path {
                file: "spec/old_rule.md".into(),
                prefix: "spec/".into()
            }
        );
        assert!(need.required());
        let unknown = needed(true, &core(), Err("cut short"));
        assert_eq!(unknown, SignoffNeed::Unknown("cut short".into()));
        assert!(unknown.required(), "an unread list is never `not needed`");
        assert!(!needed(true, &core(), Ok(&[change("specs/x", None)])).required());
    }

    #[test]
    fn name_status_output_parses_renames_and_refuses_garbage() {
        let out = b"M\0src/a.rs\0R087\0spec/old.md\0tests/new.md\0A\0hgl/n.hgl\0D\0gone\0";
        let parsed = parse_name_status(out).unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[1].path, "tests/new.md");
        assert_eq!(parsed[1].previous_path.as_deref(), Some("spec/old.md"));
        assert_eq!(parsed[1].status, "renamed");
        assert_eq!(parsed[3].status, "removed");
        assert_eq!(parse_name_status(b"").unwrap(), vec![]);
        assert!(parse_name_status(b"R100\0only-one\0").is_none());
        assert!(parse_name_status(b"X\0a\0").is_none());
        assert!(parse_name_status(b"M\0").is_none());
    }
}
