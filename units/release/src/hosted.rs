//! `hgl-ai-release hosted STEP`: what the workflow on GitHub does for a release (hgl-ai#8210), from
//! the scripts of `ci/`. What is decided is in [`crate::assets`], [`crate::formula`] and
//! [`crate::tap`]; here is what they go by, and what follows. The hosted actions, the signing and
//! the trial of the formula by Homebrew stay in the workflow.
//!
//! A step takes what it needs from the environment that the workflow gives it, and the names of the
//! files, the tap and the template from the release list. It runs in the checkout of the released
//! commit (`docs/hosted.md`).

mod files;
mod package;
pub mod programs;
mod tap;

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::{
    Clock,
    adaptor::stamp::sha256_hex,
    command::{Done, WithValue},
    hub::is_head,
};
use serde_json::{Value, json};

use crate::{
    assets::{self, Act, Attested, Files, Manifest, Plan, Start},
    figures::Live,
    git::{Copies, Shelf},
    github::{
        Client, Session,
        figures::Public,
        hosted::{Held, This},
        http::Transport,
    },
    list::{Entry, How, List, Target},
    redact::line,
};
use programs::{Cmd, Programs};

const TARGET: &str = "{target}";
const WORKFLOWS: &str = ".github/workflows";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Say whether the release is out, which run's files it takes, or that it builds.
    Plan,
    /// Check every archive before any of them is used.
    Verify,
    Publish,
    Formula {
        out: String,
    },
    Package {
        target: String,
    },
    Tap,
}

impl Step {
    pub fn parse(words: &[&str]) -> Option<Self> {
        Some(match words {
            ["plan"] => Self::Plan,
            ["verify"] => Self::Verify,
            ["publish"] => Self::Publish,
            ["formula", "--out", out] => Self::Formula {
                out: (*out).to_owned(),
            },
            ["package", target] if !target.starts_with('-') => Self::Package {
                target: (*target).to_owned(),
            },
            ["tap"] => Self::Tap,
            _ => return None,
        })
    }
}

/// A run of the workflow, in one of its steps.
pub struct Run {
    pub env: BTreeMap<OsString, OsString>,
    /// The checkout.
    pub root: PathBuf,
    pub list: Arc<List>,
    pub http: Arc<dyn Transport>,
    pub programs: Box<dyn Programs>,
    pub clock: Arc<dyn Clock>,
}

impl Run {
    /// An error is shown as one of the workflow too.
    pub async fn step(&self, step: &Step) -> Result<Done> {
        let done = match step {
            Step::Plan => self.plan().await,
            Step::Verify => self.verify(),
            Step::Publish => self.publish().await,
            Step::Formula { out } => self.formula(out),
            Step::Package { target } => self.package(target),
            Step::Tap => self.tap().await,
        };
        done.map_err(|why| {
            let text = format!("::error::{}", line(&format!("{why:#}")));
            WithValue::new(why, json!({})).text(text).into()
        })
    }

    /// A variable that is set and not empty, as it is: a start by hand gives some of them.
    fn word(&self, name: &str) -> Result<&str> {
        let word = self.env.get(std::ffi::OsStr::new(name));
        let word = word.and_then(|word| word.to_str());
        let word = word.filter(|word| !word.is_empty());
        word.with_context(|| format!("{name} is not set"))
    }

    fn number(&self, name: &str) -> Result<u64> {
        let number = self.word(name)?.parse();
        number.ok().with_context(|| format!("{name} is no number"))
    }

    fn temp(&self) -> Result<&Path> {
        self.word("RUNNER_TEMP").map(Path::new)
    }

    /// Where the files are that were built.
    fn dist(&self) -> Result<PathBuf> {
        Ok(self.temp()?.join("dist"))
    }

    /// Tell the steps and jobs that come after.
    fn tell(&self, text: &str) -> Result<()> {
        let path = self.word("GITHUB_OUTPUT")?;
        let file = fs::OpenOptions::new().append(true).create(true).open(path);
        let mut file = file.context("GITHUB_OUTPUT cannot be opened")?;
        Ok(file.write_all(text.as_bytes())?)
    }

    fn commit(&self) -> Result<&str> {
        let commit = self.word("RELEASE_COMMIT")?;
        ensure!(is_head(commit), "RELEASE_COMMIT is not a whole commit");
        Ok(commit)
    }

    fn slug(&self) -> Result<(&str, &str)> {
        let slug = self.word("GITHUB_REPOSITORY")?.split_once('/');
        slug.context("GITHUB_REPOSITORY is not OWNER/NAME")
    }

    /// The release of this repository, by the list.
    fn entry(&self) -> Result<&Entry> {
        let (_, repo) = self.slug()?;
        let entry = self.list.release(repo);
        entry.with_context(|| format!("{} is not released by the list", line(repo)))
    }

    /// The version, which is also the tag.
    fn version(&self) -> Result<&str> {
        let (version, how) = (self.word("VERSION")?, &self.entry()?.how);
        let scheme = how
            .counted()
            .context("the list has no scheme of versions")?;
        ensure!(
            scheme.parts(version).is_some(),
            "{} is no version of this release",
            line(version)
        );
        ensure!(
            how.tag_of(version) == version,
            "a tag that is not the version alone is not served"
        );
        Ok(version)
    }

    /// The files of the release, by the list.
    fn files(&self, version: &str) -> Result<Files> {
        let How::Sources(release) = &self.entry()?.how else {
            bail!("the list does not say which files this release has");
        };
        let pages = release.targets.iter().filter_map(|target| match target {
            Target::GithubRelease {
                assets, targets, ..
            } => Some((&assets[..], targets)),
            Target::HomebrewTap { .. } => None,
        });
        let pages: Vec<_> = pages.collect();
        let [([asset], targets)] = pages[..] else {
            bail!("the list has to name one archive for each target");
        };
        ensure!(
            asset.contains(TARGET) && !targets.is_empty(),
            "the list has to name one archive for each target"
        );
        let asset = asset.replace("{version}", version);
        let of = |target: &String| (target.clone(), asset.replace(TARGET, target));
        Ok(Files {
            archives: targets.iter().map(of).collect(),
        })
    }

    /// The file of the workflow that publishes: the one in the checkout with the name that the list
    /// has. The workflow that runs this step may be another one, and is not asked.
    fn workflow(&self) -> Result<String> {
        let [name] = self.entry()?.how.workflows()[..] else {
            bail!("the list has to name one workflow for this release");
        };
        let mut found = Vec::new();
        let dir = fs::read_dir(self.root.join(WORKFLOWS));
        for entry in dir.with_context(|| format!("the checkout has no {WORKFLOWS}"))? {
            let file = entry?.file_name().into_string();
            let file = file.ok().context("a workflow's file has no plain name")?;
            if file.ends_with(".yml") || file.ends_with(".yaml") {
                let text = fs::read_to_string(self.root.join(WORKFLOWS).join(&file))?;
                // Any that cannot be read could have the name too.
                let workflow: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text)
                    .with_context(|| format!("{WORKFLOWS}/{file} is no YAML"))?;
                if workflow["name"].as_str() == Some(name) {
                    found.push(file);
                }
            }
        }
        match &mut found[..] {
            [file] => Ok(std::mem::take(file)),
            all => bail!(
                "{} files of {WORKFLOWS} have the name {name}, not one",
                all.len()
            ),
        }
    }

    fn public(&self) -> Result<Public> {
        let (api, web) = (
            self.word("GITHUB_API_URL")?,
            self.word("GITHUB_SERVER_URL")?,
        );
        Public::hosted(api, web, self.slug()?.0)
    }

    fn client(&self, public: Public) -> Result<Client> {
        let figures = Arc::new(Live::fixed(public));
        // No step uses a copy of a repository.
        let shelf = Shelf::new(self.temp()?.join("release-copies"));
        let git = Arc::new(Copies::new(shelf, figures.clone(), self.list.clone()));
        let (list, http) = (self.list.clone(), self.http.clone());
        Ok(Client::new(figures, list, http, git, self.clock.clone()))
    }

    /// This repository, with the token of the run.
    fn session<'a>(&self, client: &'a Client) -> Result<Session<'a>> {
        client.given(self.slug()?.1, self.word("GH_TOKEN")?)
    }

    async fn has_tag(&self, session: &Session<'_>, tag: &str, commit: &str) -> Result<()> {
        let at = session.at(&format!("tags/{tag}")).await?;
        ensure!(
            at.as_deref() == Some(commit),
            "the tag {tag} is not at the released commit any more"
        );
        Ok(())
    }

    fn start(&self) -> Result<Start> {
        let from = self.word("GITHUB_REF")?.to_owned();
        let is_by_hand = self.word("GITHUB_EVENT_NAME")? == "workflow_dispatch";
        let input = |name: &str| self.word(name).unwrap_or_default().to_owned();
        Ok(Start {
            from,
            commit: input("RELEASE_COMMIT"),
            by_hand: is_by_hand.then(|| (input("INTENT_ID"), input("INTENT_COMMIT"))),
        })
    }

    async fn plan(&self) -> Result<Done> {
        let start = self.start()?;
        let version = self.version()?;
        let files = self.files(version)?;
        let none = BTreeMap::new();
        // A start that is refused, or from a branch, asks GitHub nothing.
        let mut plan = assets::plan(&start, &files, None, &none, &[])?;
        if plan != Plan::Rehearse {
            plan = self.plan_tag(&start, version, &files).await?;
        }
        let (published, build, run) = match plan {
            Plan::Published => (true, false, String::new()),
            Plan::Reuse(run) => (false, false, run.to_string()),
            Plan::Build | Plan::Rehearse => (false, true, String::new()),
        };
        let text = format!("published={published}\nbuild={build}\nbuild_run={run}\n");
        self.tell(&text)?;
        let value = json!({ "published": published, "build": build, "build_run": run });
        Ok(Done::new(value, text))
    }

    async fn plan_tag(&self, start: &Start, tag: &str, files: &Files) -> Result<Plan> {
        ensure!(
            start.from == format!("refs/tags/{tag}"),
            "the tag of the run is not the version {tag}"
        );
        let file = self.workflow()?;
        let this = This {
            file: &file,
            tag,
            commit: &start.commit,
            run: self.number("GITHUB_RUN_ID")?,
            attempt: self.number("GITHUB_RUN_ATTEMPT")?,
        };
        let client = self.client(self.public()?)?;
        let session = self.session(&client)?;
        let held = session.held(tag).await?;
        let release = held.as_ref().map(|held| &held.release);
        let sidecars = files.archives.values();
        let sidecars: Vec<_> = sidecars.map(|name| format!("{name}.sha256")).collect();
        let sidecars = match release {
            Some(release) if !release.draft => session.texts_of(release, &sidecars).await?,
            _ => BTreeMap::new(),
        };
        // Once all is out, no run matters.
        if let Ok(Plan::Published) = assets::plan(start, files, release, &sidecars, &[]) {
            return Ok(Plan::Published);
        }
        let artifact = format!("{}-", self.slug()?.1);
        let built = session.built(&this, &artifact).await?;
        assets::plan(start, files, release, &sidecars, &built)
    }

    fn verify(&self) -> Result<Done> {
        let files = self.files(self.version()?)?;
        let verified = self.verified(&files);
        let manifest = match self.word("BUILD_RUN") {
            Ok(run) => verified.with_context(|| {
                format!(
                    "the files are of the earlier run {run}, which is taken again each time. If \
                     the release has no files yet, delete that run's artifacts and run all jobs \
                     again. Otherwise keep them for the owner"
                )
            })?,
            Err(_) => verified?,
        };
        // The next job loads the files again. This binds it to those that were looked at.
        let text = files::shown(&manifest);
        self.tell(&format!("manifest<<EOF\n{text}EOF\n"))?;
        Ok(Done::new(json!({ "manifest": manifest }), text))
    }

    fn verified(&self, files: &Files) -> Result<Manifest> {
        let (dist, from) = (self.dist()?, self.word("GITHUB_REF")?);
        let (web, slug) = (
            self.word("GITHUB_SERVER_URL")?,
            self.word("GITHUB_REPOSITORY")?,
        );
        let signer = format!("{web}/{slug}/{WORKFLOWS}/{}", self.workflow()?);
        let (mut archives, mut beside) = (Manifest::new(), BTreeMap::new());
        for name in files.names() {
            let path = dist.join(&name);
            if !path.is_file() {
                continue;
            }
            match files.archives.values().any(|archive| *archive == name) {
                true => drop(archives.insert(name, files::sum(&path)?)),
                false => drop(beside.insert(name, fs::read(path)?)),
            }
        }
        let mut attested = BTreeMap::new();
        for archive in archives.keys() {
            let bundle = format!("{archive}.sigstore.json");
            let Some(bytes) = beside.get(&bundle).filter(|bytes| !bytes.is_empty()) else {
                continue;
            };
            let sum = sha256_hex(bytes);
            let proof = self.attested(&dist, archive, &bundle, sum, &format!("{signer}@{from}"));
            attested.insert(archive.clone(), proof?);
        }
        assets::verify(files, from, &signer, &archives, &beside, &attested)
    }

    /// Have the signature checked, and read what was signed. A branch can have the tag's short name
    /// and commit, so the whole ref is asked for.
    fn attested(
        &self,
        dist: &Path,
        archive: &str,
        bundle: &str,
        sum: String,
        signer: &str,
    ) -> Result<Attested> {
        let args = [
            "attestation",
            "verify",
            archive,
            "--bundle",
            bundle,
            "--repo",
            self.word("GITHUB_REPOSITORY")?,
            "--cert-identity",
            signer,
            "--source-ref",
            self.word("GITHUB_REF")?,
            "--cert-oidc-issuer",
            "https://token.actions.githubusercontent.com",
            "--format",
            "json",
        ];
        let said = self.programs.run(&Cmd::new("gh", &args, dist));
        let said = said.with_context(|| format!("the attestation of {archive} does not hold"))?;
        let said: Value = serde_json::from_str(&said)
            .with_context(|| format!("gh gave no JSON for the attestation of {archive}"))?;
        let word = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let all = said.as_array().into_iter().flatten().flat_map(|one| {
            let result = &one["verificationResult"];
            let by = &result["signature"]["certificate"];
            let subjects = result["statement"]["subject"].as_array();
            subjects.into_iter().flatten().map(|subject| Attested {
                checksum: word(&subject["digest"]["sha256"]),
                by: word(&by["subjectAlternativeName"]),
                from: word(&by["sourceRepositoryRef"]),
                bundle: sum.clone(),
            })
        });
        let all: Vec<_> = all.collect();
        // One attestation can be of several files.
        let own = files::sum(&dist.join(archive))?;
        let its = all.iter().find(|one| one.checksum == own);
        its.or(all.first())
            .cloned()
            .with_context(|| format!("gh named nothing that the attestation of {archive} is for"))
    }

    async fn publish(&self) -> Result<Done> {
        let (tag, commit) = (self.version()?, self.commit()?);
        let (dist, files) = (self.dist()?, self.files(tag)?);
        let now = files::manifest(&dist, &files)?;
        let verified = files::parsed(self.word("VERIFIED_MANIFEST")?)?;
        // The release is not even looked at for other files.
        ensure!(
            now == verified,
            "the files are not those that were verified"
        );
        let client = self.client(self.public()?)?;
        let session = self.session(&client)?;
        let name = format!("tags/{tag}");
        // The tag is read after the files, here and before the draft goes out: it can move meanwhile.
        let mut held = session.held(tag).await?;
        let at = session.at(&name).await?;
        let (repo, slug) = (&self.entry()?.repo, self.word("GITHUB_REPOSITORY")?);
        if let Some(Held { release, .. }) = &held
            && !release.draft
            && release.assets.is_empty()
        {
            bail!(
                "the release {tag} is published with no files. Delete it and keep the tag, then \
                 run the failed jobs again: gh release delete {tag} --yes --repo {slug}"
            );
        }
        let release = held.as_ref().map(|held| &held.release);
        let acts = assets::publish(&verified, &now, commit, at.as_deref(), release)?;
        for act in &acts {
            match act {
                Act::Create => {
                    let title = format!("{repo} {tag}");
                    held = Some(session.draft(tag, commit, &title).await?);
                }
                Act::Delete(id) => session.take_away(*id).await?,
                Act::Upload(file) => {
                    let args = ["release", "upload", tag, "--repo", slug, file];
                    self.programs.run(&Cmd::new("gh", &args, &dist))?;
                }
                Act::Publish => {
                    let draft = held.as_ref().context("the release has no page")?.id;
                    let now = session.held(tag).await?;
                    let at = session.at(&name).await?;
                    let now = now.context("GitHub does not show the release")?;
                    ensure!(now.id == draft, "GitHub shows another release of {tag}");
                    if assets::at_last(&verified, commit, at.as_deref(), &now.release)? {
                        session.let_out(draft).await?;
                    }
                }
            }
        }
        let text = match acts.is_empty() {
            true => format!("the release {tag} has the verified files; nothing to change"),
            false => format!("the release {tag} is published"),
        };
        Ok(Done::new(json!({ "changes": acts.len() }), text))
    }
}
