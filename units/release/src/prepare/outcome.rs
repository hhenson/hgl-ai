//! What a release does once its workflows ended well (hgl-ai#4356; the design on hgl-ai#4341,
//! section 3): every published file is compared with its checksum and the set of files with the
//! list, the tap's pull request is checked and merged, the forge gets the tap and, last, the tag,
//! and `evt.release.published` ends the run.
//!
//! As in [`super::publish`] each step first reads what is there. What is not there yet is looked
//! for again until the limit. What is wrong stops the run, and nothing of it can be done by
//! giving up the number, since the release is out: a person puts it right, and `again` goes on.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::{
    Draft,
    clock::{parse_stamp, utc_stamp, whole_second_up},
    hub::{About, new_id},
};
use serde_json::{Value, json};

use super::{
    Held, Preparer,
    prove::Looked,
    publish::{NOT_LET_OUT, is_let_out},
    question::{is_overridden, valid_yes},
    rehearse::Late,
    set_step,
};
use crate::{
    figures::Figures,
    formula,
    list::Entry,
    published::{self, Aim, Archive, Page},
    run::ProofState,
    schema,
    sources::{Publisher, Wrong},
    tap::{self, Checks, Pull, Tap},
    waits::{self, Announced, Link, TapHead},
};

pub(super) const TAP: &str = "tap";
const PYPI: &str = "check-pypi";
const FORGE_TAG: &str = "forge-tag";
const EVENT: &str = "event";
const PUBLISHED: &str = "evt.release.published";

/// One step of a release that is out, and what it goes by.
pub(super) struct Out<'a> {
    pub r: &'a Entry,
    pub figures: &'a Figures,
    pub publisher: &'a dyn Publisher,
    pub step: &'a str,
    pub version: String,
    pub tag: String,
    pub cut: String,
}

/// What a person has to put right, before `again`.
fn late(why: impl Into<String>) -> anyhow::Error {
    Late(why.into()).into()
}

/// An error of a comparison: trying again does not mend it.
fn stops<T>(went: Result<T>) -> Result<T> {
    went.map_err(|e| late(format!("{e:#}")))
}

impl Out<'_> {
    /// The release page, which has to be there by now.
    async fn page(&self) -> Result<Page> {
        let page = self.publisher.released(&self.r.repo, &self.tag).await;
        let page = page.context("the release page cannot be read")?;
        page.with_context(|| format!("GitHub shows no release page of {}", self.tag))
    }

    /// Whether every one of these formulae of the tap at `at` is that of this release: each
    /// address is one of its files, with the checksum of that, and where the list has a template
    /// not one line is another. The outer error is a read that failed, which is tried again. The
    /// inner one says what is wrong.
    async fn formulae(
        &self,
        preparer: &Preparer,
        tap: &Tap,
        only: Option<&str>,
        page: &Page,
        at: &str,
    ) -> Result<Result<()>> {
        let names = tap.formulae.iter();
        for (name, template) in names.filter(|(name, _)| only.is_none_or(|only| only == name)) {
            let file = formula::file(name);
            let text = self.publisher.text(&tap.repo, &file, at).await;
            let text = text.with_context(|| format!("{file} of {} cannot be read", tap.repo))?;
            let Some(text) = text else {
                return Ok(Err(anyhow::anyhow!("{} has no {file}", tap.repo)));
            };
            if let Err(why) = formula::is_right(name, &self.version, &text, page) {
                return Ok(Err(why));
            }
            let Some(template) = template else { continue };
            let asked = [(self.cut.as_str(), template.as_str())];
            let held = preparer.forge.texts(&self.r.repo, &asked).await;
            let held = held.context("the template of the formula cannot be read")?;
            let Some(held) = held.into_iter().next().flatten() else {
                return Ok(Err(anyhow::anyhow!("the cut has no {template}")));
            };
            let sums = self.sums(name, page);
            let rendered = match formula::render(&held, &page.slug, &self.version, &sums) {
                Ok(rendered) => rendered,
                Err(why) => return Ok(Err(why)),
            };
            if !formula::is_rendered(name, &self.version, &rendered, &text, page) {
                return Ok(Err(anyhow::anyhow!(
                    "{file} is not what {template} gives at the cut, with at most the stanza of a \
                     published bottle"
                )));
            }
        }
        Ok(Ok(()))
    }

    /// The checksum of each archive of a formula, by its target.
    fn sums(&self, formula: &str, page: &Page) -> BTreeMap<String, String> {
        let before = format!("{formula}-{}-", self.version);
        let names = page.files.iter().map(|file| file.asset.name.as_str());
        let of = names.filter_map(|name| {
            let target = name.strip_prefix(&before)?.strip_suffix(".tar.gz")?;
            Some((target.to_owned(), page.digest(name)?.to_owned()))
        });
        of.collect()
    }
}

impl Preparer {
    pub(super) async fn outcome(&self, out: &Out<'_>, held: &mut Held) -> Result<Looked> {
        let went = match out.step {
            PYPI if !out.r.pypi.is_empty() => self.on_index(out, held).await,
            TAP => self.tap(out, held).await,
            FORGE_TAG => self.tag_forge(out, held).await,
            EVENT => self.announce(out, held).await,
            _ => self.check_target(out, held).await,
        };
        // The number stays: what is wrong now is put right where it is.
        went.map_err(|e| match e.is::<Wrong>() {
            true => late(format!("{e:#}")),
            false => e,
        })
    }

    // --- What came out ------------------------------------------------------------------

    async fn check_target(&self, out: &Out<'_>, held: &mut Held) -> Result<Looked> {
        let name = out.step.strip_prefix("check-").unwrap_or(out.step);
        match stops(published::aim(out.r, name, &out.version))? {
            Aim::Files(archives) => check_files(out, &archives).await?,
            Aim::Formula(formula) => {
                let tap = stops(Tap::of(out.r, &out.version))?;
                let tap = tap.context("the list has no tap for the formula")?;
                let page = out.page().await?;
                let is_right = out.formulae(self, &tap, Some(&formula), &page, "main");
                stops(is_right.await?)?;
            }
            Aim::Market(plugin) => {
                let page = out.publisher.marketed(&plugin, &out.version).await?;
                let url = page.with_context(|| {
                    format!("the Marketplace does not have the version {}", out.version)
                })?;
                let name = "JetBrains Marketplace".into();
                self.links(out, held, vec![(name, url)]).await?;
            }
        }
        self.done(held, out.step, false).await?;
        Ok(Looked::On)
    }

    async fn on_index(&self, out: &Out<'_>, held: &mut Held) -> Result<Looked> {
        let mut links = Vec::new();
        for package in &out.r.pypi {
            let version = &out.version;
            let of = out.publisher.indexed(package, version).await?;
            let of =
                of.with_context(|| format!("the package index does not have {package} {version}"))?;
            let lacking = published::lacking(&out.r.pypi_files, version, &of);
            ensure!(
                lacking.is_empty() && !of.files.is_empty(),
                "not published: {package} {version} {}",
                lacking.join(" ")
            );
            for file in &of.files {
                let read = out.publisher.index_file(file).await?;
                stops(published::is_as_indexed(file, &read))?;
            }
            links.push((format!("PyPI: {package}"), of.page));
        }
        self.links(out, held, links).await?;
        self.done(held, out.step, false).await?;
        Ok(Looked::On)
    }

    /// Keep where the packages of this step are to be seen.
    async fn links(&self, out: &Out<'_>, held: &Held, links: Vec<(String, String)>) -> Result<()> {
        let mut w = waits::of(self.hub.as_ref(), &held.run).await?;
        w.waits.links.retain(|link| link.step != out.step);
        let links = links.into_iter().map(|(name, url)| Link {
            step: out.step.to_owned(),
            name,
            url,
        });
        w.waits.links.extend(links);
        w.save(self.hub.as_ref()).await?;
        Ok(())
    }

    // --- The tap ------------------------------------------------------------------------

    /// Everything is read at each look, and the checks last: a head that moved, or a check that
    /// was started again after it had passed, is never merged on an earlier look's word.
    async fn tap(&self, out: &Out<'_>, held: &mut Held) -> Result<Looked> {
        let tap = stops(Tap::of(out.r, &out.version))?;
        let tap = tap.context("the list has no tap")?;
        let is_first = held.run.step(TAP).is_none();
        let page = out.page().await?;
        let mut is_merged = false;
        loop {
            let pulls = out.publisher.pulls(&tap.repo, &tap.branch).await;
            let pulls = pulls.context("the pull requests of the tap cannot be read")?;
            let Some(pull) = stops(tap::the_one(&tap, &pulls))? else {
                // Without one its `main` has to have the formulae already.
                let right = out.formulae(self, &tap, None, &page, "main").await?;
                if let Err(why) = right {
                    return Err(late(format!(
                        "{} has no pull request from {}, and on its main {why:#}",
                        tap.repo, tap.branch
                    )));
                }
                self.tap_to_forge(&tap, None).await?;
                self.done(held, TAP, is_first).await?;
                return Ok(Looked::On);
            };
            let what = format!("the pull request {} of {}", pull.number, tap.repo);
            let wrong = |why: anyhow::Error| late(format!("{what} is not right: {why:#}"));
            let files = out.publisher.changed(&tap.repo, pull).await;
            let files = files.with_context(|| format!("the files of {what} cannot be read"))?;
            tap::changes_formulae_alone(&tap, &files).map_err(wrong)?;
            let at = pull.merged.as_ref().unwrap_or(&pull.head);
            let right = out.formulae(self, &tap, None, &page, at).await?;
            right.map_err(wrong)?;
            if let Some(commit) = &pull.merged {
                self.tap_to_forge(&tap, Some(commit)).await?;
                let url = Some(pull.url.clone());
                let found = is_first && !is_merged;
                self.show(held, TAP, true, url, None, found).await?;
                return Ok(Looked::On);
            }
            ensure!(!is_merged, "GitHub merged {what} and does not show it yet");
            if !is_let_out(&held.run) {
                return Err(late(format!("{what} is open and right. {NOT_LET_OUT}")));
            }
            if !tap.merges {
                return Err(late(format!(
                    "{what} is open and right, and the list does not let the unit merge it. Merge \
                     it on GitHub, and the command goes on"
                )));
            }
            // Before the checks, since it can take long.
            self.is_on_forge(out).await?;
            if let Some(next) = self.wait_for_checks(out, held, &tap, pull).await? {
                return Ok(next);
            }
            self.begin(held, TAP).await?;
            let merged = out.publisher.merge(&tap.repo, pull.number, &pull.head);
            merged
                .await
                .with_context(|| format!("{what} is not merged"))?;
            tracing::info!(tap = %tap.repo, pull = pull.number, head = %pull.head, "merged");
            is_merged = true;
        }
    }

    /// `None`: each check of the list has passed at the head of the pull request.
    async fn wait_for_checks(
        &self,
        out: &Out<'_>,
        held: &mut Held,
        tap: &Tap,
        pull: &Pull,
    ) -> Result<Option<Looked>> {
        let what = format!("the pull request {} of {}", pull.number, tap.repo);
        let hub = self.hub.as_ref();
        let runs = out.publisher.checked(&tap.repo, &pull.head).await;
        let runs = runs.with_context(|| format!("the checks of {what} cannot be read"))?;
        let (why, is_shown) = match tap::stand(tap, &pull.head, &runs) {
            Checks::Passed => return Ok(None),
            Checks::Failed(why) => {
                return Err(late(format!(
                    "{what} is not merged: {why}, see {}",
                    pull.url
                )));
            }
            Checks::Wait { why, is_shown } => (why, is_shown),
        };
        let now = self.now();
        let mut w = waits::of(hub, &held.run).await?;
        // Another head has its checks anew.
        let known = w.waits.tap.take().filter(|tap| tap.head == pull.head);
        let known = known.unwrap_or_else(|| TapHead {
            head: pull.head.clone(),
            since: utc_stamp(now),
        });
        let since = parse_stamp(&known.since).unwrap_or(now);
        w.waits.tap = Some(known);
        w.save(hub).await?;
        let limit = match is_shown {
            true => out.figures.limit(out.r)?,
            false => out.figures.start_wait,
        };
        let until = whole_second_up(since + limit);
        if now >= until {
            return Err(late(format!(
                "{what} is not merged: {why} after {}s, see {}",
                limit.num_seconds(),
                pull.url
            )));
        }
        let (url, limit) = (Some(pull.url.clone()), Some(utc_stamp(until)));
        self.show(held, TAP, false, url, limit, false).await?;
        let next = (now + out.figures.watch_every).min(until);
        Ok(Some(Looked::Waits(Some(next))))
    }

    /// The forge's tap forward to GitHub's, once that has `commit`. A commit that only the
    /// forge's has stops it, as it stops the sync.
    async fn tap_to_forge(&self, tap: &Tap, commit: Option<&str>) -> Result<()> {
        let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
        let repo = tap.repo.as_str();
        if let Some(commit) = commit {
            let has = github.on_main(repo, commit).await;
            ensure!(
                has.with_context(|| format!("GitHub's main of {repo} cannot be read"))?,
                "GitHub's main of {repo} does not show {commit} yet"
            );
        }
        let look = async || -> Result<String> {
            let seen = forge.look(repo).await;
            let seen = seen.with_context(|| format!("the forge's {repo} cannot be read"))?;
            Ok(seen.main)
        };
        let from = look().await?;
        let main = github.take_main(repo).await?;
        if from == main {
            return Ok(());
        }
        if let Some(own) = forge.beyond(repo, &from, &main).await?.first() {
            return Err(late(format!(
                "the forge's main of {repo} holds {}, which GitHub's lacks, so it cannot follow. \
                 Merge that commit on GitHub, and the command goes on",
                own.commit
            )));
        }
        let pushed = forge.push_main(repo, &main, &from).await;
        // The answer to a push can be lost, and the sync can have been first: what counts is what
        // is there.
        let there = look().await?;
        if there != main {
            pushed.with_context(|| format!("the forge did not take main of {repo}"))?;
            bail!("the forge's main of {repo} is at {there}, not at {main}");
        }
        tracing::info!(%repo, commit = %main, "the forge has the tap");
        Ok(())
    }

    // --- The end ------------------------------------------------------------------------

    /// Whether the forge has the tag, on the cut. On another commit it stops the run.
    async fn is_on_forge(&self, out: &Out<'_>) -> Result<bool> {
        let (repo, tag, cut) = (out.r.repo.as_str(), &out.tag, &out.cut);
        let seen = self.forge.look(repo).await;
        seen.context("the forge cannot be read")?;
        let at = self.forge.own_tag(repo, tag).await;
        match at.context("the tag on the forge cannot be read")? {
            None => Ok(false),
            Some(at) if at == *cut => Ok(true),
            Some(at) => Err(late(format!(
                "the forge has the tag {tag} at {at}, not at the cut {cut}. Take it away there, and \
                 the command goes on. Do not abandon the run: the release is out"
            ))),
        }
    }

    /// The tag comes to the forge last, since there it means that the release is out.
    async fn tag_forge(&self, out: &Out<'_>, held: &mut Held) -> Result<Looked> {
        let (repo, tag, cut) = (out.r.repo.as_str(), &out.tag, &out.cut);
        let is_first = held.run.step(FORGE_TAG).is_none();
        if self.is_on_forge(out).await? {
            self.done(held, FORGE_TAG, is_first).await?;
            return Ok(Looked::On);
        }
        self.landing(out).await?;
        self.begin(held, FORGE_TAG).await?;
        // All of that can have taken long. If it moved, the next look says so.
        let at = out.publisher.tag_at(repo, tag).await;
        let at = at.context("the tag on GitHub cannot be read")?;
        ensure!(
            at.as_ref() == Some(cut),
            "GitHub does not show the tag {tag} at the cut any more"
        );
        let pushed = self.forge.push_tag(repo, tag, cut).await;
        // As with any push: what counts is what is there.
        if !self.is_on_forge(out).await? {
            pushed.with_context(|| format!("the forge did not take the tag {tag}"))?;
            bail!("the forge took the tag {tag} and does not show it yet");
        }
        self.done(held, FORGE_TAG, false).await?;
        tracing::info!(%repo, %tag, %cut, "tagged on the forge");
        Ok(Looked::On)
    }

    /// The tree of the cut, which has to be on the forge's `main` as it was last seen.
    async fn landing(&self, out: &Out<'_>) -> Result<String> {
        let repo = out.r.repo.as_str();
        let main = self.forge.look(repo).await;
        let main = main.context("the forge cannot be read")?.main;
        let line = self.forge.line(repo, &main).await?;
        let cut = line.into_iter().find(|landing| landing.commit == out.cut);
        let cut = cut.ok_or_else(|| late("the cut is not on the forge's main"))?;
        Ok(cut.tree)
    }

    /// Say that the release is out, and end the run.
    async fn announce(&self, out: &Out<'_>, held: &mut Held) -> Result<Looked> {
        let hub = self.hub.as_ref();
        let mut w = waits::of(hub, &held.run).await?;
        let known = match w.waits.published.clone() {
            Some(known) => known,
            None => {
                let new = Announced {
                    event: new_id(),
                    body: self.body(out, held, &w.waits.links).await?,
                };
                w.waits.published = Some(new.clone());
                w.save(hub).await?;
                new
            }
        };
        let about = About {
            repo: Some(out.r.repo.clone()),
            ..About::default()
        };
        let event = Draft::new(PUBLISHED, known.body)
            .id(&known.event)
            .about(about);
        hub.publish(event).await?;
        let at = utc_stamp(self.now());
        set_step(&mut held.value, EVENT, json!({ "state": "done", "at": at }));
        held.value["state"] = json!("published");
        held.value["ended_at"] = json!(at);
        self.save(held).await?;
        tracing::info!(repo = %out.r.repo, version = %out.version, "the release is out");
        Ok(Looked::On)
    }

    async fn body(&self, out: &Out<'_>, held: &Held, packages: &[Link]) -> Result<Value> {
        let run = &held.run;
        let mut links = Vec::new();
        // Of one without a workflow the tag is all that is published.
        let page = out.publisher.released(&out.r.repo, &out.tag).await;
        if let Some(page) = page.context("the release page cannot be read")? {
            links.push(json!({ "name": "Release page", "url": page.url }));
        }
        let packages = packages.iter();
        links.extend(packages.map(|link| json!({ "name": link.name, "url": link.url })));
        let mut body = json!({
            // The tag is on the cut itself.
            "release_commit": out.cut,
            "fork_commit": out.cut,
            "tree": self.landing(out).await?,
            "history": "full",
            "tag": out.tag,
            "version": out.version,
            "confirmed_at": utc_stamp(self.now()),
            "links": links,
        });
        let passed = run.proofs.iter().filter(|p| p.state == ProofState::Passed);
        for proof in passed {
            for (key, id) in [("builds", &proof.build), ("runs", &proof.run)] {
                if let Some(id) = id {
                    body[key][&proof.platform] = json!(id);
                }
            }
        }
        if let Some(approval) = run.approval {
            body["approval"] = json!(approval.word());
        }
        if valid_yes(run)
            && let (Some(answer), Some(question)) = (&run.answer, &run.question)
        {
            body["answer"] = json!({
                "id": answer.id, "thread": question.id, "at": answer.at,
            });
        }
        if is_overridden(run)
            && let Some(id) = &run.override_id
        {
            body["override"] = json!(id);
            body["missing"] = json!(run.missing);
        }
        let steps = held.value["steps"].as_array().into_iter().flatten();
        let aside = steps.filter(|step| {
            let is_check = |name: &str| name.starts_with("check-");
            step["state"] == "set_aside" && step["name"].as_str().is_some_and(is_check)
        });
        let aside: Vec<_> = aside
            .map(|step| json!({ "step": step["name"], "override": step["override"] }))
            .collect();
        if !aside.is_empty() {
            body["set_aside"] = json!(aside);
        }
        ensure!(
            schema::accepts(&format!("{PUBLISHED}.v1"), &body),
            "the event of the release does not match its contract"
        );
        Ok(body)
    }
}

/// The files of the release page: each that the list names is there, no other one is, and each
/// is what its checksum says, by its bytes.
async fn check_files(out: &Out<'_>, archives: &[Archive]) -> Result<()> {
    let page = out.page().await?;
    let missing = published::missing(archives, &page);
    ensure!(
        missing.is_empty(),
        "not published on the release page of {}: {}",
        out.tag,
        missing.join(", ")
    );
    let others = published::unlisted(out.r, &out.version, &page);
    if !others.is_empty() {
        return Err(late(format!(
            "the release page of {} has files that the list does not name: {}",
            out.tag,
            others.join(", ")
        )));
    }
    let mut read = BTreeMap::new();
    for file in &page.files {
        let name = &file.asset.name;
        let sum = out.publisher.file(&out.r.repo, file.asset.id).await;
        let sum = sum.with_context(|| format!("{name} of the release page cannot be read"))?;
        read.insert(name.clone(), sum);
    }
    stops(published::compare(archives, &page, &read))
}
