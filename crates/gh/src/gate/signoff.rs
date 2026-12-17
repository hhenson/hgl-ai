use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Family, ReceiptKind, Verdict};

use super::{Facts, SeenReceipt, carry, moved_in, read_receipts, unresolved_threads};
use crate::forge::{Forge, LandingTarget};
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

#[derive(Default)]
pub(super) struct ReviewExclusions {
    pub current: Vec<Family>,
    pub ineligible: BTreeSet<u64>,
}

/// GPT routing uses the same path requirement and exact or carried signers
/// as the landing gate. Missing approval remains a separate landing check.
pub(super) async fn review_exclusions(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    (number, head): (u64, &str),
    main: &str,
    answers: impl Iterator<Item = (u64, Family)> + Send,
) -> Result<ReviewExclusions> {
    let rules = s.gate_rules(repo);
    if !rules.signoff_paths.is_empty() {
        let changes = Box::pin(files(forge, s, repo, main, head)).await;
        if !needed(
            true,
            &rules.signoff_paths,
            changes.as_deref().map_err(|_| "unreadable"),
        )
        .required()
        {
            return Ok(ReviewExclusions::default());
        }
    }
    let pr = forge.fetch_pr(repo, number).await?;
    if pr.head != head {
        return Err(crate::Error::Invalid(
            "head moved while reading review exclusions".into(),
        ));
    }
    let facts = Facts {
        pr,
        main: Some(main.into()),
        ..Facts::default()
    };
    let signoffs = read_signoffs(bus, s, repo, number).await?;
    let mut result = ReviewExclusions::default();
    if signoffs.is_empty() {
        return Ok(result);
    }
    // Resolve once per distinct prefix. A later exact sign-off may replace
    // an earlier carried one, so today's signer set cannot decide history.
    let mut prefix = signoffs.len();
    let mut decision = Box::pin(decide(forge, s, repo, &facts, &rules, &signoffs)).await?;
    if let Signoff::Architect(families) = &decision {
        result.current.extend(families);
    }
    for (seq, family) in answers {
        let end = signoffs.partition_point(|r| r.source_seq < seq);
        if end == 0 {
            continue;
        }
        if end != prefix {
            decision = Box::pin(decide(forge, s, repo, &facts, &rules, &signoffs[..end])).await?;
            prefix = end;
        }
        if matches!(&decision, Signoff::Architect(signers) if signers.contains(&family))
            || matches!(decision, Signoff::Unverified(_))
        {
            result.ineligible.insert(seq);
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
    Box::pin(decide(forge, s, repo, f, rules, &signoffs)).await
}

async fn decide(
    forge: &impl Forge,
    s: &Settings,
    repo: &str,
    f: &Facts,
    rules: &GateRules,
    signoffs: &[SeenReceipt],
) -> Result<Signoff> {
    let pr = &f.pr;
    let families = signers_at(signoffs, &pr.head);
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
        let (mine, theirs) = super::update_files(forge, repo, signed, main).await?;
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
