//! What the workflow that publishes a release's files decides, from what it read at GitHub and in
//! its own directory (hgl-ai#4355, from `ci/release-plan.sh`, `ci/verify-release.sh` and
//! `ci/publish-release.sh`; FORGE-12). Nothing here reads or writes. The workflow keeps the hosted
//! actions, the signing and the check of a signature itself; it does not call this yet
//! (hgl-ai#7203).
//!
//! A second build can give other files, so what was built once for a tag is used again, and a
//! file that is out is never replaced by another one.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::hub::is_head;
use serde::Deserialize;

use crate::redact::line;

/// The files of a release: each archive with its checksum and its attestation.
#[derive(Clone, Debug)]
pub struct Files {
    /// The build targets, each with its archive.
    pub archives: BTreeMap<String, String>,
}

fn sidecar(archive: &str) -> String {
    format!("{archive}.sha256")
}

fn bundle(archive: &str) -> String {
    format!("{archive}.sigstore.json")
}

impl Files {
    /// Every name, an archive before what belongs to it.
    pub fn names(&self) -> Vec<String> {
        let of = |archive: &String| [archive.clone(), sidecar(archive), bundle(archive)];
        self.archives.values().flat_map(of).collect()
    }
}

/// A file of the release at GitHub.
#[derive(Clone, Debug, Deserialize)]
pub struct Asset {
    pub id: u64,
    pub name: String,
    /// `uploaded`, or `starter` where an upload broke off.
    pub state: String,
    pub size: u64,
    /// `sha256:` and the checksum that GitHub computed.
    pub digest: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Release {
    pub draft: bool,
    pub assets: Vec<Asset>,
}

impl Release {
    fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|asset| asset.name == name)
    }

    /// Whether everything is out: each archive as its checksum file says, with its attestation.
    /// `sidecars`: the text of each checksum file there, by its name.
    fn is_complete(&self, files: &Files, sidecars: &BTreeMap<String, String>) -> bool {
        let uploaded = |name: &str| self.asset(name).filter(|a| a.state == "uploaded");
        !self.draft
            && files.archives.values().all(|archive| {
                let out = uploaded(archive).and_then(|a| a.digest.as_deref());
                let out = out.and_then(|digest| digest.strip_prefix("sha256:"));
                let side = sidecar(archive);
                let said = uploaded(&side).and_then(|_| sidecars.get(&side));
                let said = said.and_then(|text| checksum(text));
                out.is_some()
                    && out == said
                    && uploaded(&bundle(archive)).is_some_and(|a| a.size > 0)
            })
    }
}

/// The checksum that a sidecar names, whatever file it names beside it.
fn checksum(text: &str) -> Option<&str> {
    let first = text.split_whitespace().next()?;
    is_checksum(first).then_some(first)
}

fn is_checksum(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b"0123456789abcdef".contains(&b))
}

/// How the workflow was started.
#[derive(Clone, Debug)]
pub struct Start {
    /// The whole ref, such as `refs/tags/2026.12.1`.
    pub from: String,
    /// The commit that is there.
    pub commit: String,
    /// By hand: the intent's id and the commit that it is for.
    pub by_hand: Option<(String, String)>,
}

/// An earlier run of this workflow that is over, or an earlier attempt of this one.
#[derive(Clone, Debug)]
pub struct Built {
    pub run: u64,
    pub from: String,
    pub commit: String,
    /// The targets whose build passed, and those whose files are kept still.
    pub passed: BTreeSet<String>,
    pub kept: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// From a branch: build and check, and publish nothing.
    Rehearse,
    /// All of it is out.
    Published,
    /// Publish what this run built.
    Reuse(u64),
    Build,
}

/// What a run of the workflow is to do. An error is a stop that only a person can end.
pub fn plan(
    start: &Start,
    files: &Files,
    release: Option<&Release>,
    sidecars: &BTreeMap<String, String>,
    built: &[Built],
) -> Result<Plan> {
    let Some(tag) = start.from.strip_prefix("refs/tags/") else {
        return Ok(Plan::Rehearse);
    };
    ensure!(!files.archives.is_empty(), "the release has no files");
    let commit = &start.commit;
    ensure!(is_head(commit), "the tag is at no commit");
    if let Some((id, of)) = &start.by_hand {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"._:-".contains(&b);
        ensure!(
            (1..=128).contains(&id.len()) && id.bytes().all(plain),
            "a start by hand on a tag needs the id of its intent"
        );
        ensure!(
            is_head(of),
            "a start by hand on a tag needs the whole commit"
        );
        ensure!(
            of == commit,
            "the tag {tag} is at {commit}, not at the intent's commit {of}: nothing is published"
        );
    }
    if release.is_some_and(|release| release.is_complete(files, sidecars)) {
        return Ok(Plan::Published);
    }
    // One of a branch with the tag's name is not it.
    let its = built
        .iter()
        .filter(|b| b.from == start.from && b.commit == *commit);
    let targets = files.archives.keys();
    let whole = its.filter(|b| {
        targets
            .clone()
            .all(|target| b.passed.contains(target) && b.kept.contains(target))
    });
    if let Some(first) = whole.min_by_key(|b| b.run) {
        return Ok(Plan::Reuse(first.run));
    }
    let there = release.map_or(0, |release| release.assets.len());
    ensure!(
        there == 0,
        "the release {tag} has {there} files, and no run at {commit} kept what it built. A second \
         build can give other ones, so none is made: the owner decides whether to discard the release"
    );
    Ok(Plan::Build)
}

/// What the attestation of a file says, once its signature was checked.
#[derive(Clone, Debug)]
pub struct Attested {
    pub checksum: String,
    /// The workflow that signed it, as `FILE@REF`.
    pub by: String,
    pub from: String,
}

/// The checksum of each file, which binds the publication to what was verified.
pub type Manifest = BTreeMap<String, String>;

/// Check every archive before any of them is used. `actual`: the checksum of each file that is
/// there. `sidecars`: the text of each checksum file. `workflow`: the file that signs.
pub fn verify(
    files: &Files,
    from: &str,
    workflow: &str,
    actual: &Manifest,
    sidecars: &BTreeMap<String, String>,
    attested: &BTreeMap<String, Attested>,
) -> Result<Manifest> {
    let signer = format!("{workflow}@{from}");
    for archive in files.archives.values() {
        let own = actual.get(archive);
        let own = own.with_context(|| format!("{archive} is missing"))?;
        let said = sidecars.get(&sidecar(archive));
        let said = said.and_then(|text| checksum(text));
        ensure!(
            said == Some(own.as_str()),
            "the checksum of {archive} is not the one in its file"
        );
        let proof = attested.get(archive);
        let proof = proof.with_context(|| format!("{archive} has no attestation"))?;
        ensure!(
            proof.checksum == *own && proof.by == signer && proof.from == from,
            "the attestation of {archive} is not for it, or not by {signer}"
        );
    }
    let sum = |name: String| -> Result<(String, String)> {
        let sum = actual.get(&name).cloned();
        let sum = sum.with_context(|| format!("{name} is missing"))?;
        Ok((name, sum))
    };
    files.names().into_iter().map(sum).collect()
}

/// One change of the release at GitHub, in the order in which they are made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Make the draft on the tag.
    Create,
    /// Take away what an upload that broke off has left.
    Delete(u64),
    Upload(String),
    /// Publish the draft, once [`is_ready`] says so.
    Publish,
}

/// What is to be done to have the verified files out. Every file is looked at first: with one that
/// is another, nothing is changed. None: they are out.
pub fn publish(
    verified: &Manifest,
    now: &Manifest,
    commit: &str,
    tag_at: Option<&str>,
    release: Option<&Release>,
) -> Result<Vec<Act>> {
    ensure!(
        now == verified && !now.is_empty(),
        "the files are not those that were verified"
    );
    ensure!(
        tag_at == Some(commit),
        "the tag is not at the verified commit any more"
    );
    let mut acts = Vec::new();
    let empty = Release {
        draft: true,
        assets: Vec::new(),
    };
    if release.is_none() {
        acts.push(Act::Create);
    }
    let release = release.unwrap_or(&empty);
    let (mut deleted, mut missing, mut others) = (Vec::new(), Vec::new(), Vec::new());
    for (name, sum) in now {
        match release.asset(name) {
            None => missing.push(name.clone()),
            Some(asset) if is_same(asset, sum) => {}
            Some(asset) if release.draft && asset.state == "starter" => {
                deleted.push(Act::Delete(asset.id));
                missing.push(name.clone());
            }
            Some(_) => others.push(line(name)),
        }
    }
    if !others.is_empty() {
        bail!(
            "the release has other files than were verified, and nothing is changed: {}. The owner \
             decides whether to discard it",
            others.join(", ")
        );
    }
    if !release.draft {
        ensure!(
            missing.is_empty(),
            "the release is published and lacks {}",
            missing.join(", ")
        );
        return Ok(acts);
    }
    acts.extend(deleted);
    acts.extend(missing.into_iter().map(Act::Upload));
    acts.push(Act::Publish);
    Ok(acts)
}

fn is_same(asset: &Asset, sum: &str) -> bool {
    let digest = asset.digest.as_deref();
    let digest = digest.and_then(|digest| digest.strip_prefix("sha256:"));
    asset.state == "uploaded" && digest == Some(sum)
}

/// Right before [`Act::Publish`], by what GitHub has then: the tag is where it was, and the draft
/// has each file as it was verified.
pub fn is_ready(verified: &Manifest, commit: &str, tag_at: Option<&str>, draft: &Release) -> bool {
    let has = |(name, sum): (&String, &String)| {
        draft.asset(name).is_some_and(|asset| is_same(asset, sum))
    };
    tag_at == Some(commit) && !verified.is_empty() && verified.iter().all(has)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG: &str = "refs/tags/2026.12.1";
    const BRANCH: &str = "refs/heads/2026.12.1";
    const SIGNER: &str = "release.yml";

    fn commit() -> String {
        "a".repeat(40)
    }

    fn files() -> Files {
        let of = |target: &str| (target.to_owned(), format!("{target}.tar.gz"));
        Files {
            archives: ["linux", "macos"].map(of).into(),
        }
    }

    /// The checksum of each file: another one for each.
    fn sums() -> Manifest {
        let names = files().names().into_iter().enumerate();
        names.map(|(n, name)| (name, format!("{n:064x}"))).collect()
    }

    fn sidecars() -> BTreeMap<String, String> {
        let text = |archive: &String| (sidecar(archive), format!("{}  other\n", sums()[archive]));
        files().archives.values().map(text).collect()
    }

    fn release(draft: bool, names: &[String]) -> Release {
        let asset = |(n, name): (usize, &String)| Asset {
            id: 100 + n as u64,
            name: name.clone(),
            state: "uploaded".into(),
            size: 7,
            digest: Some(format!("sha256:{}", sums()[name])),
        };
        Release {
            draft,
            assets: names.iter().enumerate().map(asset).collect(),
        }
    }

    fn start(from: &str) -> Start {
        Start {
            from: from.into(),
            commit: commit(),
            by_hand: None,
        }
    }

    fn built(run: u64, from: &str) -> Built {
        let all: BTreeSet<_> = files().archives.into_keys().collect();
        Built {
            run,
            from: from.into(),
            commit: commit(),
            passed: all.clone(),
            kept: all,
        }
    }

    fn planned(start: &Start, release: Option<&Release>, built: &[Built]) -> Result<Plan> {
        plan(start, &files(), release, &sidecars(), built)
    }

    #[test]
    fn a_branch_rehearses_and_a_start_by_hand_is_for_its_commit_alone() {
        assert_eq!(planned(&start(BRANCH), None, &[]).unwrap(), Plan::Rehearse);
        assert_eq!(planned(&start(TAG), None, &[]).unwrap(), Plan::Build);
        for (id, of, good) in [
            ("intent-1", commit(), true),
            ("", commit(), false),
            ("a b", commit(), false),
            ("intent-1", "a".repeat(12), false),
            ("intent-1", "b".repeat(40), false),
        ] {
            let by_hand = Some((id.to_owned(), of));
            let start = Start {
                by_hand,
                ..start(TAG)
            };
            let plan = planned(&start, None, &[]);
            assert_eq!(plan.is_ok(), good, "{start:?}");
        }
    }

    #[test]
    fn what_was_built_for_the_tag_is_used_again_and_no_second_build_is_mixed_in() {
        let all = files().names();
        let start = start(TAG);
        let whole = release(false, &all);
        assert_eq!(planned(&start, Some(&whole), &[]).unwrap(), Plan::Published);
        // Each of these is not all of it.
        let mut empty = whole.clone();
        empty.assets.last_mut().unwrap().size = 0;
        let mut other = whole.clone();
        other.assets[0].digest = Some(format!("sha256:{}", "f".repeat(64)));
        for part in [empty, other, release(true, &all), release(false, &all[1..])] {
            let kept = [built(9, TAG), built(4, TAG), built(1, BRANCH)];
            assert_eq!(planned(&start, Some(&part), &kept).unwrap(), Plan::Reuse(4));
            let why = planned(&start, Some(&part), &[built(1, BRANCH)]).unwrap_err();
            assert!(why.to_string().contains("the owner decides"), "{why}");
        }
        // Files that GitHub keeps no longer, a failed build, and another commit.
        let mut gone = built(4, TAG);
        gone.kept.remove("macos");
        let mut failed = built(5, TAG);
        failed.passed.remove("linux");
        let mut old = built(6, TAG);
        old.commit = "b".repeat(40);
        let plan = planned(&start, Some(&release(true, &[])), &[gone, failed, old]);
        assert_eq!(plan.unwrap(), Plan::Build);
    }

    #[test]
    fn every_archive_is_verified_with_its_own_checksum_and_the_whole_ref() {
        let attested = |from: &str| -> BTreeMap<String, Attested> {
            let of = |archive: &String| {
                let proof = Attested {
                    checksum: sums()[archive].clone(),
                    by: format!("{SIGNER}@{from}"),
                    from: from.into(),
                };
                (archive.clone(), proof)
            };
            files().archives.values().map(of).collect()
        };
        let check = |actual: &Manifest, sidecars: &_, attested: &_| {
            verify(&files(), TAG, SIGNER, actual, sidecars, attested)
        };
        let good = attested(TAG);
        assert_eq!(check(&sums(), &sidecars(), &good).unwrap(), sums());
        assert!(check(&sums(), &sidecars(), &attested(BRANCH)).is_err());

        let (first, last) = ("linux.tar.gz", "macos.tar.gz");
        let mut swapped = sidecars();
        swapped.insert(sidecar(last), swapped[&sidecar(first)].clone());
        assert!(check(&sums(), &swapped, &good).is_err());
        let mut others = good.clone();
        others.insert(last.into(), good[first].clone());
        assert!(check(&sums(), &sidecars(), &others).is_err());
        others.remove(last);
        assert!(check(&sums(), &sidecars(), &others).is_err());
        let mut lacks = sums();
        lacks.remove(&bundle(last));
        assert!(check(&lacks, &sidecars(), &good).is_err());
    }

    #[test]
    fn a_draft_is_finished_and_published_once() {
        let (all, sums, at) = (files().names(), sums(), commit());
        let acts = |release: Option<&Release>| publish(&sums, &sums, &at, Some(&at), release);
        let uploads = |names: &[String]| {
            let mut names = names.to_vec();
            names.sort();
            names.into_iter().map(Act::Upload).collect::<Vec<_>>()
        };
        let new = [vec![Act::Create], uploads(&all), vec![Act::Publish]].concat();
        assert_eq!(acts(None).unwrap(), new);
        let mut part = release(true, &all[..2]);
        part.assets[1].state = "starter".into();
        part.assets[1].digest = None;
        let rest = [
            vec![Act::Delete(101)],
            uploads(&all[1..]),
            vec![Act::Publish],
        ];
        assert_eq!(acts(Some(&part)).unwrap(), rest.concat());
        let whole = release(true, &all);
        assert_eq!(acts(Some(&whole)).unwrap(), [Act::Publish]);
        assert!(is_ready(&sums, &at, Some(&at), &whole));
        assert!(!is_ready(&sums, &at, None, &whole));
        assert!(!is_ready(&sums, &at, Some(&at), &part));
        assert!(acts(Some(&release(false, &all))).unwrap().is_empty());
    }

    #[test]
    fn one_file_that_is_another_leaves_every_other_one_as_it_is() {
        let (all, sums, at) = (files().names(), sums(), commit());
        let acts = |release: &Release| publish(&sums, &sums, &at, Some(&at), Some(release));
        // The last one conflicts, an earlier one broke off and others are missing.
        let mut draft = release(true, &[all[0].clone(), all[5].clone()]);
        draft.assets[0].state = "starter".into();
        draft.assets[1].digest = Some("sha256:0".into());
        let why = acts(&draft).unwrap_err().to_string();
        assert!(
            why.contains(&all[5]) && why.contains("nothing is changed"),
            "{why}"
        );
        for names in [&all[1..], &[]] {
            assert!(acts(&release(false, names)).is_err(), "{names:?}");
        }
        let whole = release(true, &all);
        let moved = "b".repeat(40);
        for tag in [None, Some(moved.as_str())] {
            assert!(publish(&sums, &sums, &at, tag, Some(&whole)).is_err());
        }
        let mut other = sums.clone();
        other.insert(all[2].clone(), "f".repeat(64));
        assert!(publish(&sums, &other, &at, Some(&at), Some(&whole)).is_err());
    }
}
