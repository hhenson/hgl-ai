//! What the workflow that publishes a release's files decides, from what it read at GitHub and in
//! its own directory (hgl-ai#4355, from `ci/release-plan.sh`, `ci/verify-release.sh` and
//! `ci/publish-release.sh`; FORGE-12). Nothing here reads or writes. The workflow keeps the hosted
//! actions and the signing. [`crate::hosted`] has the signatures checked and does what is decided
//! here; the workflow does not call it yet (hgl-ai#7203).
//!
//! A second build can give other files, so what was built once for a tag is used again, and a
//! file that is out is never replaced by another one.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::{adaptor::stamp::sha256_hex, hub::is_head};
use serde::Deserialize;

use crate::{published, redact::line};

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
                let said = said.and_then(|text| checksum(text, archive));
                out.is_some()
                    && out == said
                    && uploaded(&bundle(archive)).is_some_and(|a| a.size > 0)
            })
    }
}

/// The checksum that the sidecar of an archive gives for it, by its name.
fn checksum<'a>(text: &'a str, archive: &str) -> Option<&'a str> {
    published::sum_named(text, archive).filter(|sum| is_checksum(sum))
}

pub(crate) fn is_checksum(text: &str) -> bool {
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
    /// The checksum of the bundle in which it was found.
    pub bundle: String,
}

/// The checksum of each file, which binds the publication to what was verified.
pub type Manifest = BTreeMap<String, String>;

/// Check every archive before any of them is used. `archives`: the checksum of each that is there.
/// `beside`: each checksum file and each bundle, as it is there. What is checked is what the
/// manifest then names. `workflow`: the file that signs.
pub fn verify(
    files: &Files,
    from: &str,
    workflow: &str,
    archives: &Manifest,
    beside: &BTreeMap<String, Vec<u8>>,
    attested: &BTreeMap<String, Attested>,
) -> Result<Manifest> {
    let signer = format!("{workflow}@{from}");
    let there = |name: &str| {
        let bytes = beside.get(name).filter(|bytes| !bytes.is_empty());
        bytes.with_context(|| format!("{name} is missing or empty"))
    };
    let mut manifest = Manifest::new();
    for archive in files.archives.values() {
        let own = archives.get(archive).filter(|own| **own != sha256_hex(b""));
        let own = own.with_context(|| format!("{archive} is missing or empty"))?;
        let (side, proof) = (sidecar(archive), bundle(archive));
        let said = there(&side)?;
        let text = std::str::from_utf8(said).ok();
        let said_sum = text.and_then(|text| checksum(text, archive));
        ensure!(
            said_sum == Some(own.as_str()),
            "{side} does not give the checksum of {archive}, by its name and alone"
        );
        let bundle_sum = sha256_hex(there(&proof)?);
        let its = attested.get(archive);
        let its = its.with_context(|| format!("{archive} has no attestation"))?;
        ensure!(
            its.bundle == bundle_sum
                && its.checksum == *own
                && its.by == signer
                && its.from == from,
            "the attestation of {archive} is not for it, not by {signer} or not the one in its file"
        );
        manifest.insert(archive.clone(), own.clone());
        manifest.insert(side, sha256_hex(said));
        manifest.insert(proof, bundle_sum);
    }
    ensure!(!manifest.is_empty(), "the release has no files");
    Ok(manifest)
}

/// One change of the release at GitHub, in the order in which they are made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Make the draft on the tag.
    Create,
    /// Take away what an upload that broke off has left.
    Delete(u64),
    Upload(String),
    /// Publish the draft, once [`at_last`] says so.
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
    let (mut deleted, mut missing) = (Vec::new(), Vec::new());
    let mut others = unknown(now, release);
    for (name, sum) in now {
        match release.asset(name) {
            None => missing.push(name.clone()),
            Some(asset) if is_same(asset, sum) => {}
            Some(asset) if release.draft && asset.state == "starter" && asset.size == 0 => {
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

/// The names of the files that the release has and nobody verified.
fn unknown(verified: &Manifest, release: &Release) -> Vec<String> {
    let names = release.assets.iter().map(|asset| &asset.name);
    let names = names.filter(|name| !verified.contains_key(*name));
    names.map(|name| line(name)).collect()
}

/// Right before [`Act::Publish`], by what GitHub has then: whether the draft is to be published.
/// `false`: somebody has published it since, and it is right. An error: it is not what was
/// verified, or the tag was moved.
pub fn at_last(
    verified: &Manifest,
    commit: &str,
    tag_at: Option<&str>,
    release: &Release,
) -> Result<bool> {
    ensure!(
        tag_at == Some(commit),
        "the tag is not at the verified commit any more"
    );
    let has = |(name, sum): (&String, &String)| {
        let asset = release.asset(name);
        asset.is_some_and(|asset| is_same(asset, sum))
    };
    ensure!(
        !verified.is_empty() && verified.iter().all(has) && unknown(verified, release).is_empty(),
        "the release does not have exactly the files that were verified"
    );
    Ok(release.draft)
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
        let text = |archive: &String| {
            (
                sidecar(archive),
                format!("{}  {archive}\n", sums()[archive]),
            )
        };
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

    fn extra() -> Asset {
        Asset {
            id: 900,
            name: "extra.tar.gz".into(),
            state: "uploaded".into(),
            size: 7,
            digest: Some(format!("sha256:{}", "e".repeat(64))),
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
        let archives: Manifest = files()
            .archives
            .into_values()
            .map(|name| (name.clone(), sums()[&name].clone()))
            .collect();
        let mut beside: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for (name, text) in sidecars() {
            beside.insert(name, text.into_bytes());
        }
        for name in archives.keys() {
            let name = bundle(name);
            beside.insert(name.clone(), name.into_bytes());
        }
        let attested = |from: &str| -> BTreeMap<String, Attested> {
            let of = |archive: &String| {
                let proof = Attested {
                    checksum: archives[archive].clone(),
                    by: format!("{SIGNER}@{from}"),
                    from: from.into(),
                    bundle: sha256_hex(&beside[&bundle(archive)]),
                };
                (archive.clone(), proof)
            };
            archives.keys().map(of).collect()
        };
        let good = attested(TAG);
        let check = |beside: &BTreeMap<String, Vec<u8>>, attested: &BTreeMap<String, Attested>| {
            verify(&files(), TAG, SIGNER, &archives, beside, attested)
        };
        // The manifest names just what was looked at.
        let mut whole = archives.clone();
        for (name, bytes) in &beside {
            whole.insert(name.clone(), sha256_hex(bytes));
        }
        assert_eq!(check(&beside, &good).unwrap(), whole);
        assert!(check(&beside, &attested(BRANCH)).is_err());

        let (first, last) = ("linux.tar.gz", "macos.tar.gz");
        for of in [sidecar, bundle] {
            // Missing, empty, another text, and that of the other archive.
            let other = beside[&of(first)].clone();
            for bytes in [None, Some(Vec::new()), Some(b"other".to_vec()), Some(other)] {
                let mut changed = beside.clone();
                match bytes {
                    None => changed.remove(&of(last)),
                    Some(bytes) => changed.insert(of(last), bytes),
                };
                let why = check(&changed, &good).unwrap_err().to_string();
                assert!(why.contains(last), "{why}");
            }
        }
        let mut others = good.clone();
        others.insert(last.into(), good[first].clone());
        assert!(check(&beside, &others).is_err());
        others.remove(last);
        assert!(check(&beside, &others).is_err());
        let mut lacks = archives.clone();
        lacks.insert(last.into(), sha256_hex(b""));
        assert!(verify(&files(), TAG, SIGNER, &lacks, &beside, &good).is_err());
        lacks.remove(last);
        assert!(verify(&files(), TAG, SIGNER, &lacks, &beside, &good).is_err());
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
        (part.assets[1].digest, part.assets[1].size) = (None, 0);
        let rest = [
            vec![Act::Delete(101)],
            uploads(&all[1..]),
            vec![Act::Publish],
        ];
        assert_eq!(acts(Some(&part)).unwrap(), rest.concat());
        let whole = release(true, &all);
        assert_eq!(acts(Some(&whole)).unwrap(), [Act::Publish]);
        let last = |tag: Option<&str>, release: &Release| at_last(&sums, &at, tag, release);
        assert!(last(Some(&at), &whole).unwrap());
        assert!(last(None, &whole).is_err() && last(Some(&at), &part).is_err());
        // Somebody published it in between: that is no second write.
        assert!(!last(Some(&at), &release(false, &all)).unwrap());
        let mut more = whole.clone();
        more.assets.push(extra());
        assert!(last(Some(&at), &more).is_err());
        assert!(acts(Some(&release(false, &all))).unwrap().is_empty());
    }

    #[test]
    fn one_file_that_is_another_leaves_every_other_one_as_it_is() {
        let (all, sums, at) = (files().names(), sums(), commit());
        let acts = |release: &Release| publish(&sums, &sums, &at, Some(&at), Some(release));
        // The last one conflicts, an earlier one broke off and others are missing.
        let mut draft = release(true, &[all[0].clone(), all[5].clone()]);
        (draft.assets[0].state, draft.assets[0].size) = ("starter".into(), 0);
        draft.assets[1].digest = Some("sha256:0".into());
        let why = acts(&draft).unwrap_err().to_string();
        assert!(
            why.contains(&all[5]) && why.contains("nothing is changed"),
            "{why}"
        );
        // One that nobody verified, and what an upload left that is not empty.
        for is_draft in [true, false] {
            let mut more = release(is_draft, &all);
            more.assets.push(extra());
            let why = acts(&more).unwrap_err().to_string();
            assert!(why.contains("extra.tar.gz"), "{why}");
        }
        let mut left = release(true, &all[..1]);
        left.assets[0].state = "starter".into();
        assert!(acts(&left).is_err());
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
