//! What a release does once its workflows ended well (hgl-ai#4356; the design on hgl-ai#4341,
//! section 3): every published file is compared with its checksum and the set of files with the
//! list, the tap's pull request is checked and merged, the forge gets the tap and, last, the tag,
//! and `evt.release.published` ends the run.
//!
//! As in [`super::publish`] each step first reads what is there. What is not there yet is looked
//! for again until the limit. What is wrong stops the run, and nothing of it can be done by
//! giving up the number, since the release is out: a person puts it right, and `again` goes on.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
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
    list::{Archive, Entry},
    published::{self, Aim, Compared, Page, Wanted},
    run::{ProofState, StepState},
    schema,
    sources::{Foreign, Publisher, Wrong},
    sync,
    tap::{self, Checks, Pull, Tap},
    waits::{self, Announced, Link, TapHead},
};

pub(super) const TAP: &str = "tap";
const PYPI: &str = "check-pypi";
pub(super) const FORGE_TAG: &str = "forge-tag";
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

    /// Whether every one of these formulae of the tap at `at` is that of this release: it installs
    /// from its own archives, with their checksums, and where the list has a template not one line
    /// is another. With `is_plain` only that is looked at, and it may not have a bottle either.
    /// The outer error is a read that failed, which is tried again. The inner one says what is
    /// wrong. `true`: one from a template has a bottle.
    async fn formulae(
        &self,
        preparer: &Preparer,
        tap: &Tap,
        only: Option<&str>,
        page: &Page,
        at: &str,
        is_plain: bool,
    ) -> Result<Result<bool>> {
        let mut is_bottled = false;
        let all = tap.formulae.iter();
        for of in all.filter(|of| only.is_none_or(|only| only == of.name)) {
            if is_plain && of.template.is_none() {
                continue;
            }
            let file = formula::file(&of.name);
            let text = self.publisher.text(&tap.repo, &file, at).await;
            let text = text.with_context(|| format!("{file} of {} cannot be read", tap.repo))?;
            let Some(text) = text else {
                return Ok(Err(anyhow!("{} has no {file} at {at}", tap.repo)));
            };
            if !is_plain && let Err(why) = formula::is_right(of, &self.version, &text, page) {
                return Ok(Err(why));
            }
            let Some(template) = &of.template else {
                continue;
            };
            // After a restart the copy can be new, and has the cut only once the forge was read.
            let seen = preparer.forge.look(&self.r.repo).await;
            seen.context("the forge cannot be read")?;
            let asked = [(self.cut.as_str(), template.as_str())];
            let held = preparer.forge.texts(&self.r.repo, &asked).await;
            let held = held.context("the template of the formula cannot be read")?;
            let Some(held) = held.into_iter().next().flatten() else {
                return Ok(Err(anyhow!("the cut has no {template}")));
            };
            let sums = page.sums(&of.name, &self.version);
            let rendered = match formula::render(&held, &page.slug, &self.version, &sums) {
                Ok(rendered) => rendered,
                Err(why) => return Ok(Err(why)),
            };
            let (is_it, most) = match is_plain {
                true => (text == rendered, ""),
                false => (
                    formula::is_rendered(&of.name, &self.version, &rendered, &text, page),
                    ", with at most the stanza of a published bottle",
                ),
            };
            if !is_it {
                return Ok(Err(anyhow!(
                    "{file} at {at} is not what {template} gives at the cut{most}"
                )));
            }
            is_bottled |= text != rendered;
        }
        Ok(Ok(is_bottled))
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
            Aim::Files(_) => drop(self.verified(out, held).await?),
            Aim::Formula(formula) => {
                let tap = stops(Tap::of(out.r, &out.version))?;
                let tap = tap.context("the list has no tap for the formula")?;
                let page = self.verified(out, held).await?;
                let is_right = out.formulae(self, &tap, Some(&formula), &page, "main", false);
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

    /// The release page, with every file that the list names and no other, each of which was read
    /// and compared as it is there now. The set is looked at each time. What was read is kept by
    /// the number and the checksum of each file, so what came or was replaced since is read too,
    /// and what did not change is read once.
    async fn verified(&self, out: &Out<'_>, held: &Held) -> Result<Page> {
        let page = out.page().await?;
        let is_aside = |name: &str| is_aside(held, name);
        let wanted = stops(published::wanted(out.r, &out.version, is_aside))?;
        // With each of its checks set aside nothing is asked of the page.
        let Some(wanted) = wanted.filter(|wanted| !wanted.targets.is_empty()) else {
            return Ok(page);
        };
        check_set(out, &wanted, &page)?;
        let mut own = page.clone();
        own.files
            .retain(|file| !wanted.aside.contains(&file.asset.name));
        let now = Compared {
            files: published::identity(&own),
            archives: wanted.archives,
        };
        let mut w = waits::of(self.hub.as_ref(), &held.run).await?;
        if w.waits.verified.as_ref() != Some(&now) {
            check_bytes(out, &now.archives, &own).await?;
            w.waits.verified = Some(now);
            w.save(self.hub.as_ref()).await?;
        }
        Ok(page)
    }

    /// Before the release counts as published: its files are still those that were compared, the
    /// tap's `main` on GitHub has the formulae of these, and the forge's tap is at that commit. A
    /// formula whose own check was set aside is not looked at.
    async fn still_stands(&self, out: &Out<'_>, held: &Held) -> Result<()> {
        if stops(published::wanted(out.r, &out.version, |_| false))?.is_none() {
            return Ok(());
        }
        let page = self.verified(out, held).await?;
        let Some(mut tap) = stops(Tap::of(out.r, &out.version))? else {
            return Ok(());
        };
        tap.formulae.retain(|of| !is_aside(held, &of.target));
        let main = self.github.take_main(&tap.repo).await?;
        let right = out.formulae(self, &tap, None, &page, &main, false);
        stops(right.await?)?;
        let there = self.tap_to_forge(&tap, None).await?;
        ensure!(
            there == main,
            "the tap went on from {main} to {there} meanwhile, so it is looked at again"
        );
        Ok(())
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
            let others = published::unmatched(&out.r.pypi_files, version, &of);
            if !others.is_empty() {
                return Err(late(format!(
                    "the package index has files of {package} {version} that the list does not \
                     name: {}",
                    others.join(", ")
                )));
            }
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
        let mut is_merged = false;
        loop {
            let page = self.verified(out, held).await?;
            let pulls = out.publisher.pulls(&tap.repo, &tap.branch).await;
            let pulls = pulls.context("the pull requests of the tap cannot be read")?;
            let Some(pull) = stops(tap::the_one(&tap, &pulls))? else {
                // Without one its `main` has to have the formulae already.
                let right = out.formulae(self, &tap, None, &page, "main", false).await?;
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
            // Of one that is merged both: what was merged is not all that the merge can hold.
            let mut is_bottled = false;
            for at in [Some(&pull.head), pull.merged.as_ref()]
                .into_iter()
                .flatten()
            {
                let right = out.formulae(self, &tap, None, &page, at, false).await?;
                is_bottled |= right.map_err(wrong)?;
            }
            if is_bottled {
                // The bottle was built from that one.
                let first = out.publisher.first_commit(&tap.repo, pull.number).await;
                let first = first.with_context(|| format!("the commits of {what}"))?;
                let right = out.formulae(self, &tap, None, &page, &first, true).await?;
                right.map_err(|why| wrong(why.context("before its bottle")))?;
            }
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
            self.is_on_forge(out).await?;
            let now = published::identity(&self.verified(out, held).await?);
            ensure!(
                now == published::identity(&page),
                "the files of the release page changed meanwhile, so {what} is looked at again"
            );
            self.begin(held, TAP).await?;
            // Last of all that is read: one can be started again on the same head.
            if let Some(next) = self.wait_for_checks(out, held, &tap, pull).await? {
                return Ok(next);
            }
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

    /// The forge's tap forward to GitHub's, once that has `commit`, and where it is then. A commit that only the
    /// forge's has stops it, as it stops the sync.
    async fn tap_to_forge(&self, tap: &Tap, commit: Option<&str>) -> Result<String> {
        let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
        let repo = tap.repo.as_str();
        if let Some(commit) = commit {
            let has = github.on_main(repo, commit).await;
            ensure!(
                has.with_context(|| format!("GitHub's main of {repo} cannot be read"))?,
                "GitHub's main of {repo} does not show {commit} yet"
            );
        }
        let went = sync::follow(forge, github, repo, &mut |_| {}).await;
        let main = went.map_err(|e| match e.downcast_ref::<Foreign>().map(|own| own.commit.clone()) {
            Some(own) => late(format!(
                "the forge's main of {repo} holds {own}, which GitHub's lacks, so it cannot follow. \
                 Merge that commit on GitHub, and the command goes on"
            )),
            None => e.context(format!("the forge does not have the tap {repo}")),
        })?;
        tracing::info!(%repo, commit = %main, "the forge has the tap");
        Ok(main)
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
            self.keep_turn(repo);
            self.begin(held, FORGE_TAG).await?;
            self.still_stands(out, held).await?;
            self.done(held, FORGE_TAG, is_first).await?;
            return Ok(Looked::On);
        }
        self.landing(out).await?;
        self.begin(held, FORGE_TAG).await?;
        self.still_stands(out, held).await?;
        // All of that can have taken long. If it moved, the next look says so.
        let at = out.publisher.tag_at(repo, tag).await;
        let at = at.context("the tag on GitHub cannot be read")?;
        ensure!(
            at.as_ref() == Some(cut),
            "GitHub does not show the tag {tag} at the cut any more"
        );
        self.keep_turn(repo);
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

    /// When `evt.release.published` with `event` was stored on the hub, if it was.
    pub(super) async fn published_at(&self, repo: &str, event: &str) -> Result<Option<String>> {
        let msg = self.hub.fetch(event).await?;
        let published = msg.filter(|m| {
            m.env.kind == PUBLISHED
                && m.env
                    .about
                    .as_ref()
                    .and_then(|a| a.repo.as_deref())
                    .is_none_or(|of| of == repo)
        });
        Ok(published.map(|m| utc_stamp(m.env.time)))
    }

    /// Record that `evt.release.published` is out and the run is `published`.
    async fn mark_published(&self, held: &mut Held, at: &str) -> Result<()> {
        if let Some(obj) = held.value.as_object_mut() {
            obj.remove("stop");
        }
        set_step(&mut held.value, EVENT, json!({ "state": "done", "at": at }));
        held.value["state"] = json!("published");
        held.value["ended_at"] = json!(at);
        self.save(held).await
    }

    /// If `evt.release.published` for this run is already on the hub (by its saved event id in
    /// `doc.release.waits.REPO`), write the run as `published` and return `true`. A saved
    /// announcement alone does not prove delivery: only a stored event on the hub does.
    pub(super) async fn reconcile_published(&self, held: &mut Held) -> Result<bool> {
        if held.run.state != crate::run::State::Publishing {
            return Ok(false);
        }
        let Some(event) =
            waits::published_event(self.hub.as_ref(), &held.run.repo, &held.run.id).await?
        else {
            return Ok(false);
        };
        let Some(at) = self.published_at(&held.run.repo, &event).await? else {
            return Ok(false);
        };
        self.keep_turn(&held.run.repo);
        self.mark_published(held, &at).await?;
        tracing::info!(
            repo = %held.run.repo,
            version = ?held.run.version,
            %event,
            "the release is out (reconciled)"
        );
        Ok(true)
    }

    /// Reconcile a loaded run document if its `evt.release.published` event is already on the hub.
    pub(super) async fn reconcile_doc(&self, doc: &mut crate::run::Doc) -> Result<bool> {
        let Ok(run) = &doc.run else {
            return Ok(false);
        };
        if run.state != crate::run::State::Publishing {
            return Ok(false);
        }
        let mut held = Held {
            value: doc.value.clone(),
            revision: doc.revision,
            run: run.clone(),
        };
        if !self.reconcile_published(&mut held).await? {
            return Ok(false);
        }
        doc.value = held.value;
        doc.revision = held.revision;
        doc.run = Ok(held.run);
        Ok(true)
    }

    /// Say that the release is out, and end the run.
    async fn announce(&self, out: &Out<'_>, held: &mut Held) -> Result<Looked> {
        let hub = self.hub.as_ref();
        let mut w = waits::of(hub, &held.run).await?;
        let (known, was_saved) = match w.waits.published.clone() {
            Some(known) => (known, true),
            None => {
                let new = Announced {
                    event: new_id(),
                    body: self.body(out, held, &w.waits.links).await?,
                };
                w.waits.published = Some(new.clone());
                w.save(hub).await?;
                (new, false)
            }
        };
        let existing = match was_saved {
            true => self.published_at(&out.r.repo, &known.event).await?,
            false => None,
        };
        let at = match existing {
            Some(at) => at,
            None => {
                let about = About {
                    repo: Some(out.r.repo.clone()),
                    ..About::default()
                };
                let event = Draft::new(PUBLISHED, known.body)
                    .id(&known.event)
                    .about(about);
                hub.publish(event).await?;
                utc_stamp(self.now())
            }
        };
        self.mark_published(held, &at).await?;
        tracing::info!(repo = %out.r.repo, version = %out.version, "the release is out");
        Ok(Looked::On)
    }

    async fn body(&self, out: &Out<'_>, held: &Held, packages: &[Link]) -> Result<Value> {
        let run = &held.run;
        let mut links = Vec::new();
        let has_page = out.r.github_release
            || stops(published::wanted(out.r, &out.version, |_| false))?.is_some();
        let page = match has_page {
            // Without it the event is not made yet.
            true => Some(out.page().await?),
            // It can have one all the same.
            false => {
                let page = out.publisher.released(&out.r.repo, &out.tag).await;
                page.context("the release page cannot be read")?
            }
        };
        if let Some(page) = page {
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

/// Whether the check of this target was set aside.
fn is_aside(held: &Held, target: &str) -> bool {
    let step = held.run.step(&format!("check-{target}"));
    step.is_some_and(|step| step.state == StepState::SetAside)
}

/// The files of the release page: each that the list names is there, and no other one is.
fn check_set(out: &Out<'_>, wanted: &Wanted, page: &Page) -> Result<()> {
    let missing = published::missing(wanted, page);
    ensure!(
        missing.is_empty(),
        "not published on the release page of {}: {}",
        out.tag,
        missing.join(", ")
    );
    let others = published::unlisted(wanted, page);
    if !others.is_empty() {
        return Err(late(format!(
            "the release page of {} has files that the list does not name: {}",
            out.tag,
            others.join(", ")
        )));
    }
    Ok(())
}

/// Each of these files is what its checksum says, by its bytes.
async fn check_bytes(out: &Out<'_>, archives: &[Archive], page: &Page) -> Result<()> {
    let mut read = BTreeMap::new();
    for file in &page.files {
        let name = &file.asset.name;
        let sum = out.publisher.file(&out.r.repo, file.asset.id).await;
        let sum = sum.with_context(|| format!("{name} of the release page cannot be read"))?;
        read.insert(name.clone(), sum);
    }
    stops(published::compare(archives, page, &read))
}
