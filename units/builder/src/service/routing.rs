//! Placement. The kit pins the first decision. At the
//! destination only eligibility matters, even if the load has changed, and
//! for an artifact whether another builder has more of its packages by now.
use super::*;
mod own;
pub(super) mod ready;
use crate::{
    lane::{Peer, Settings, reserved_check},
    placement::{BuilderRecord, ChangeSlot, choose_serving, sdk},
};

const NOT_ELIGIBLE: &str = "builder no longer eligible: ask for a new build";
pub(super) const NO_PAIR: &str = "no eligible Ready builder and tester";

enum Target<'a> {
    Request(Option<&'a str>),
    // Local admission or retry, with the request that elected this host
    // and its live envelope when the election is new.
    Delivery(&'a str, &'a Value, Option<&'a Message>),
    // A build that moves, as a request, with what its former attempt chose from main, and
    // its record.
    Moved(Option<&'a str>, &'a Value, &'a Value),
    // A Ready on this host alone, by the recipe that is installed there.
    Pair(&'a str, &'a Value, &'a crate::Recipe),
    // An election is provisional until the owner commits the submission.
    Claim(&'a str),
    // The kit passed the request to this builder. It stays unless another has more packages.
    Passed(&'a str),
    // Any builder that is not retired, also one that takes no work now.
    Later,
    // The builder of this host alone, as if the operator had resumed it and it were up.
    Resumed(&'a str),
}

/// Who asks for a build, as placement needs it.
#[derive(Clone, Copy, Default)]
struct By<'a> {
    sender: Option<&'a str>,
    role: Option<&'a str>,
    /// An implementor that names its steps, which the rules limit by host.
    author: bool,
}

impl<'a> By<'a> {
    fn of(request: &'a Value) -> Self {
        Self {
            sender: request["env"]["sender"].as_str(),
            role: request["env"]["role"].as_str(),
            author: request::author_names_steps(request),
        }
    }
}

/// What one host gives an `iterate` build.
struct Room {
    /// It takes the steps that an author names.
    allowed: bool,
    tests: u64,
    /// Of the TEST slots, for such builds.
    most: u64,
}

impl Room {
    /// How good the host of `room` is for a build: it starts there, waits there, or is refused.
    /// A host that tells nothing may still take it, so it comes before one that surely refuses.
    fn rank(room: Option<&Self>) -> u8 {
        match room {
            Some(room) if !room.allowed => 0,
            None => 1,
            Some(room) if room.tests.min(room.most) == 0 => 2,
            Some(_) => 3,
        }
    }
}

/// The kit keeps its pass marker private and off the wire. Only a passed
/// copy keeps the shared request's reply binding when it names a host
/// (kit/src/hub.rs, `saved_reply_target_keeps_the_original_binding_after_a_pass`).
pub(super) fn passed_copy(request: &Message) -> Result<bool> {
    let mut copy = request.clone();
    // reply_target requires a subject, but Envelope::fixed omits it from
    // the binding. The placeholder stays on this local copy.
    copy.env.reply.get_or_insert_with(String::new);
    let addressed = copy.reply_target()?;
    copy.env.host = None;
    Ok(addressed == copy.reply_target()?)
}

// A request may have a perfectly good destination even when the
// requested steps or package inputs prevent a run there.
pub(super) enum Placement {
    Run(String),
    MissingInputs(String),
    AwaitingPackages(String),
    // Where to refuse it, if a builder that could is up, and why.
    InvalidSteps(Option<String>, String),
    // Only builders that are away can serve it: the first one, and why.
    Away(Box<BuilderRecord>, String),
    Unsupported,
}

impl Placement {
    fn invalid_steps(
        rows: &[BuilderRecord],
        addressed: impl Fn(&BuilderRecord) -> bool,
        reason: impl FnOnce(usize) -> String,
    ) -> Self {
        let destination = rows.iter().position(|r| r.reachable && addressed(r));
        if destination.is_none() && rows.iter().any(|r| r.reachable) {
            return Self::Unsupported;
        }
        Self::InvalidSteps(
            destination.map(|d| rows[d].label.clone()),
            reason(destination.unwrap_or(0)),
        )
    }

    pub(super) fn host(self) -> Option<String> {
        match self {
            Self::Run(host) | Self::MissingInputs(host) | Self::AwaitingPackages(host) => {
                Some(host)
            }
            Self::InvalidSteps(host, _) => host,
            Self::Away(..) | Self::Unsupported => None,
        }
    }

    fn away(rows: &[BuilderRecord], why: &HashMap<String, String>) -> Self {
        let why: Vec<_> = rows.iter().map(|r| why[&r.label].as_str()).collect();
        rows.first().map_or(Self::Unsupported, |r| {
            Self::Away(Box::new(r.clone()), why.join("; "))
        })
    }
}

/// End `r` as not run, as only `builder` could serve it and it is away.
pub(super) fn away(h: &dyn Hub, r: &mut Value, builder: &BuilderRecord, reason: &str) {
    // Not `no-builder`, which says that the platform has none at all.
    r["platform"] = json!(builder.platform);
    r["arch"] = json!(builder.arch);
    r["away"] = builder.label.clone().into();
    not_run(h, r, reason, None);
}

/// Leave out each builder that can make no new checkout, where another one that could serve
/// has its platform and CPU. The one that a request was `passed` to stays: it compares
/// itself with the others.
fn prefer_able(rows: &mut Vec<BuilderRecord>, refusing: &BTreeSet<String>, passed: Option<&str>) {
    let refuses = |row: &BuilderRecord| refusing.contains(&row.label);
    let able: Vec<_> = rows.iter().filter(|r| !refuses(r)).cloned().collect();
    rows.retain(|row| {
        let equal = |r: &BuilderRecord| r.platform == row.platform && r.arch == row.arch;
        !refuses(row) || passed == Some(row.label.as_str()) || !able.iter().any(equal)
    });
}

/// Whether a step that `recipe` has for the builder `row` takes a name that is reserved for
/// the generated checks. The checkout refuses it.
fn takes_reserved(recipe: &crate::Recipe, row: &BuilderRecord) -> bool {
    recipe.steps.iter().any(|step| {
        reserved_check(step) && step.applies(row.platform) && step.on_arch(row.arch.as_deref())
    })
}

/// The state that the operator gave the builder of `host`.
pub(super) async fn control(h: &dyn Hub, host: &str) -> Result<String> {
    match h.doc_get(&format!("doc.builder.control.{host}")).await? {
        None => Ok("active".into()),
        Some(d) => Ok(field(&d.value, "state")?.to_owned()),
    }
}

pub(crate) fn check_identity(h: &dyn Hub, cfg: &Settings) -> Result<()> {
    ensure!(
        match h.host() {
            Some(host) => host == cfg.host,
            None => cfg.peers.is_empty(),
        },
        "builder inventory does not match hub identity"
    );
    Ok(())
}

impl Worker {
    pub(super) fn check_identity(&self, h: &dyn Hub) -> Result<()> {
        check_identity(h, &self.lane.cfg)
    }

    #[cfg(test)]
    pub(super) async fn local_inventory_row(&self, h: &dyn Hub) -> Result<BuilderRecord> {
        let (rows, _, _) = self.inventory(h, &Target::Later).await?;
        rows.into_iter()
            .find(|r| r.label == self.lane.cfg.host)
            .context("missing local builder row")
    }

    /// The builders that `target` may mean, why each unreachable one is so, and which can
    /// make no new checkout now.
    async fn inventory(
        &self,
        h: &dyn Hub,
        target: &Target<'_>,
    ) -> Result<(
        Vec<BuilderRecord>,
        HashMap<String, String>,
        BTreeSet<String>,
    )> {
        let resumed = matches!(target, Target::Resumed(_));
        let later = resumed || matches!(target, Target::Later);
        let lane = &self.lane;
        let local = Peer {
            platform: lane.exec.platform(),
            arch: lane.arch.clone(),
            sdks: lane.exec.sdk_names().into_iter().collect(),
            slots: self.slots.limit(),
        };
        let now = match lane.cfg.peers.is_empty() {
            true => h.clock().now(),
            false => alive::hub_now(h, &lane.cfg.host).await?,
        };
        let mut builders = Vec::new();
        let mut why = HashMap::new();
        let mut refusing = BTreeSet::new();
        let peer_slots = lane.operating.read().peer_slots.clone();
        for (host, peer) in lane.cfg.peers.iter().chain([(&lane.cfg.host, &local)]) {
            if matches!(target, Target::Resumed(only) if only != host) {
                continue;
            }
            let here = *host == lane.cfg.host;
            // As its peers see it: away, and no builder that the platform lacks.
            let down = if !here || later {
                None
            } else if !lane.available() {
                Some(alive::cut_off(host))
            } else if self.shutdown.is_cancelled() {
                Some(format!("builder {host} is away: it is stopping"))
            } else {
                None
            };
            let state = control(h, host).await?;
            // Its successor is about to start. Until then it takes no work, and it is no
            // builder that the platform lacks (hgl-ai#3219).
            let handover = state == "handover" && !later;
            if state == "retired" && !resumed
                || !later && !handover && !matches!(state.as_str(), "active" | "draining")
            {
                continue;
            }
            let mut alive = !handover && down.is_none() && (here || resumed);
            if handover {
                let reason = format!("builder {host} is away: it hands over to its successor");
                why.insert(host.clone(), reason);
            } else if let Some(reason) = down {
                why.insert(host.clone(), reason);
            } else if !alive {
                let seen = alive::seen(h, host, now).await?;
                alive = seen.runs;
                why.insert(host.clone(), seen.reason(host));
                if seen.refuses {
                    refusing.insert(host.clone());
                }
            } else if here && lane.refuses() {
                refusing.insert(host.clone());
            }
            builders.push(serde_json::from_value(json!({
                "label":host, "platform":peer.platform, "arch":peer.arch, "sdks":peer.sdks,
                "executor":"local", "state":state, "reachable":alive, "measurement_jobs":true,
                "busy":0, "slots":peer_slots.get(host).copied().unwrap_or(peer.slots).max(1)
            }))?);
        }
        Ok((builders, why, refusing))
    }

    /// When every non-retired host that could serve an unplaced TEST build has confirmed 0
    /// or missing `builder.test_slots.<host>.<repo>`, return the settings fault.
    pub(super) async fn no_test_slot_anywhere(
        &self,
        h: &dyn Hub,
        r: &Value,
    ) -> Result<Option<String>> {
        let Some(repo) = queue::test_repo(r) else {
            return Ok(None);
        };
        let b = asked_body(&r["asked"]);
        let (rows, _, _) = self.inventory(h, &Target::Later).await?;
        let mut matching: Vec<_> = rows
            .into_iter()
            .filter(|row| {
                row.platform.as_str() != "windows"
                    && row
                        .arch
                        .as_deref()
                        .is_some_and(|cpu| ready::allows(b, row.platform.as_str(), cpu, true))
            })
            .collect();
        if matching.is_empty() {
            return Ok(None);
        }
        matching.sort_by(|a, b| a.label.cmp(&b.label));
        let mut details = Vec::with_capacity(matching.len());
        for row in &matching {
            if row.label == self.lane.cfg.host
                && self.slots.test_slot_setting(repo) == queue::TestSlotSetting::Unknown
            {
                return Ok(None);
            }
            match self.in_force_test_slots(h, &row.label, repo).await? {
                own::TestSlots::Unavailable => return Ok(None),
                own::TestSlots::InForce(Some(1..)) => return Ok(None),
                own::TestSlots::InForce(Some(0)) => details.push((row.label.as_str(), Some(0u32))),
                own::TestSlots::InForce(None) => details.push((row.label.as_str(), None)),
            }
        }
        if let [(host, configured)] = details.as_slice() {
            return Ok(queue::no_test_slot(host, repo, *configured));
        }
        let keys: Vec<_> = details
            .iter()
            .map(|(host, configured)| {
                let state = match configured {
                    Some(0) => "0",
                    _ => "not set",
                };
                format!("builder.test_slots.{host}.{repo} ({state})")
            })
            .collect();
        Ok(Some(format!(
            "{}no TEST slot on any eligible host for {repo}: {}",
            queue::SETTINGS_FAULT,
            keys.join(", ")
        )))
    }

    /// Whether some builder may still run the ended build `r` when it is asked again: one
    /// that is away or comes back later too, but no retired one.
    pub(super) async fn can_retry(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let (body, without) = (asked_body(&r["asked"]), r["without"].as_str());
        let plan = self.select_plan(h, body, By::default(), Target::Later, without, None);
        Ok(!matches!(plan.await?, Placement::Unsupported))
    }

    pub(super) async fn select(
        &self,
        h: &dyn Hub,
        b: &Value,
        sender: Option<&str>,
        destination: Option<&str>,
    ) -> Result<Option<String>> {
        let by = By {
            sender,
            role: None,
            author: false,
        };
        Ok(
            match self
                .select_plan(h, b, by, Target::Request(destination), None, None)
                .await?
            {
                Placement::InvalidSteps(..) => None,
                // A missing package permits a provisional election, but
                // a peer with the complete inputs can still take it over.
                Placement::MissingInputs(_) if destination.is_some() => None,
                other => other.host(),
            },
        )
    }

    /// The preferred builder beside the worker, where the ask names no platform or CPU.
    fn own_builder<'a>(&self, b: &Value, sender: Option<&'a str>) -> Option<&'a str> {
        let own = sender?.strip_prefix("bridge.")?;
        let cfg = &self.lane.cfg;
        (b["platform"].is_null()
            && b["arch"].is_null()
            && (own == cfg.host || cfg.peers.contains_key(own)))
        .then_some(own)
    }

    /// The builder to take over the build `r`, whose own is away: the best one, or `here` if
    /// that is fit for it. `None`: none is, or what was asked ties the build to its host.
    /// A build placed on the asking worker's sibling uses normal placement. Other
    /// builds keep the platform and CPU of their previous placement.
    pub(super) async fn takeover(
        &self,
        h: &dyn Hub,
        r: &Value,
        here: Option<&str>,
    ) -> Result<Option<String>> {
        let mut b = asked_body(&r["asked"]).clone();
        let by = By::of(&r["asked"]["request"]);
        let own = self.own_builder(&b, by.sender);
        if own.is_none_or(|own| r["host"] != own) {
            for k in ["platform", "arch"] {
                b[k] = r[k].clone();
            }
        }
        let mut shut = false;
        if let Some(here) = here {
            // Without a TEST slot here it would never start. The rules can ask for one and
            // not be in force. One without a slot for named steps waits here, if no other
            // builder is better.
            if here == self.lane.cfg.host
                && let Some(repo) = queue::test_repo(r)
            {
                if self.slots.test_slots(repo) == 0 {
                    return Ok(None);
                }
                shut = by.author && self.slots.named_slots(repo) == Some(0);
            }
            self.refresh_inputs(h, &b).await?;
            // A new request without the list of packages leaves the choice to the checkout.
            // This build has a builder already, which can have them all.
            if b["unit"] == "release" && !self.has_inputs(h, &b, r).await? {
                return Ok(None);
            }
        }
        let resolved = absent::resolved(r);
        let without = r["without"].as_str();
        if shut {
            let target = Target::Moved(None, &resolved, r);
            let best = self.select_plan(h, &b, by, target, without, task_issue(r));
            if best.await?.host().as_deref() != here {
                return Ok(None);
            }
        }
        let target = Target::Moved(here, &resolved, r);
        let plan = self.select_plan(h, &b, by, target, without, task_issue(r));
        Ok(match plan.await? {
            Placement::Run(host) => Some(host),
            _ => None,
        })
    }

    /// Whether every package that the release `r` with the ask `b` needs is known and here.
    async fn has_inputs(&self, h: &dyn Hub, b: &Value, r: &Value) -> Result<bool> {
        let resolved = absent::resolved(r);
        let packages = self
            .placement_data_at(h, b, &resolved, None)
            .await?
            .packages;
        let platform = format!("{}-{}", self.lane.exec.platform().as_str(), self.lane.arch);
        let Some(required) = packages[platform].as_object() else {
            return Ok(false);
        };
        let history = self.history(h).await?;
        let rows = values(&history);
        Ok(required.iter().all(|(unit, version)| {
            let version = version.as_str();
            version.is_some_and(|version| self.package(&rows, r, unit, version).is_some())
        }))
    }

    pub(super) async fn recheck_claim(
        &self,
        h: &dyn Hub,
        b: &Value,
        owner: Option<&str>,
    ) -> Result<Placement> {
        let target = owner.map_or(Target::Request(None), Target::Claim);
        self.select_plan(h, b, By::default(), target, None, None)
            .await
    }

    /// The limits in force for the steps that the author's build `b` names, by host. One that
    /// tells nothing is not there.
    async fn rooms(
        &self,
        h: &dyn Hub,
        b: &Value,
        rows: &[BuilderRecord],
    ) -> Result<BTreeMap<String, Room>> {
        let repo = field(b, "repo")?;
        let mut rooms = BTreeMap::new();
        for host in rows.iter().map(|r| &r.label) {
            let sign = h.doc_get(&format!("doc.builder.sign.{host}")).await?;
            let owner = sign.and_then(|d| d.value["owner"].as_i64());
            // This builder knows its own without a sign.
            let owner = owner.or((*host == self.lane.cfg.host).then_some(0));
            let limits = match owner {
                Some(owner) => self.limits_of(h, host, owner, repo).await?,
                None => None,
            };
            if let Some(limits) = limits {
                let room = Room {
                    allowed: request::unlisted(b, &limits.steps).is_none(),
                    tests: limits.tests,
                    most: limits.named.unwrap_or(u64::MAX),
                };
                rooms.insert(host.clone(), room);
            }
        }
        Ok(rooms)
    }

    #[allow(clippy::too_many_arguments)]
    async fn select_plan(
        &self,
        h: &dyn Hub,
        b: &Value,
        by: By<'_>,
        target: Target<'_>,
        without: Option<&str>,
        task: Option<u64>,
    ) -> Result<Placement> {
        self.check_identity(h)?;
        let mut pin = b["host"].as_str().map(String::from);
        let mut require = |host: &str| -> Result<()> {
            ensure!(
                pin.as_deref().is_none_or(|p| p == host),
                "conflicting build hosts"
            );
            pin = Some(host.to_owned());
            Ok(())
        };
        if let Some(tree) = b["tree"].as_str() {
            require(tree.split_once('=').context("bad tree")?.0)?;
        }
        if let Some(id) = b["for"].as_str() {
            let named = get(h, id).await?;
            let source = get(h, work(&named.value)).await?;
            ensure!(
                named.value["unit"] == b["unit"]
                    && named.value["repo"] == b["repo"]
                    && named.value["status"] == "pass"
                    && source.value["status"] == "pass"
                    && source.value["removed"] != true,
                "no matching artifact"
            );
            require(field(&source.value, "host")?)?;
        }
        let own = if pin.is_none() {
            self.own_builder(b, by.sender)
        } else {
            None
        };
        let (mut rows, why, refusing) = self.inventory(h, &target).await?;
        rows.retain(|r| {
            pin.as_ref().is_none_or(|p| *p == r.label)
                && b["platform"]
                    .as_str()
                    .is_none_or(|p| p == r.platform.as_str())
                && b["arch"]
                    .as_str()
                    .is_none_or(|a| Some(a) == r.arch.as_deref())
        });
        let addressed = |row: &BuilderRecord| match target {
            Target::Request(Some(host))
            | Target::Delivery(host, ..)
            | Target::Moved(Some(host), ..)
            | Target::Pair(host, ..) => row.label == host,
            _ => true,
        };
        let live = |row: &BuilderRecord| row.reachable;
        if let Target::Moved(_, _, r) = target {
            // One that could not run it before does not take it again.
            rows.retain(|row| !absent::sdk_mismatch(r, &row.label));
        }
        if rows.is_empty() {
            return Ok(Placement::Unsupported);
        }
        let (resolved, installed) = match target {
            Target::Moved(_, resolved, _) => (resolved, None),
            Target::Pair(_, resolved, recipe) => (resolved, Some(recipe)),
            _ => (&Value::Null, None),
        };
        let inventory::PlacementData {
            mut recipe,
            packages,
            pending_omissions,
            mut release_cut,
        } = self.placement_data_at(h, b, resolved, installed).await?;
        // A shared request can have been placed by a peer without the
        // candidate tree. Let that provisional host reach checkout even
        // when its own comparison already picks the other trigger.
        if release_cut.is_some()
            && crate::lane::compile::kept_repository(b)
            && let Target::Delivery(_, request, delivery) = target
            && delivery
                .filter(|m| m.env.host.is_some())
                .map(passed_copy)
                .transpose()?
                .unwrap_or(true)
            && !ready::pinned(h, request).await?
        {
            release_cut = None;
        }
        let trigger = request::trigger(b);
        let steps: Option<Vec<String>> = serde_json::from_value(b["steps"].clone())?;
        let judge = b["repo"]
            .as_str()
            .is_some_and(|repo| self.lane.cfg.is_judge(repo));
        let checks = judge && b["purpose"] != "main";
        let mut generated_checks = Vec::new();
        let mut alternate = None;
        if let Some(recipe) = &mut recipe {
            if b["compile_only"].is_object()
                && let Some(platform) = b["platform"].as_str()
            {
                if let Some(arch) = b["arch"].as_str() {
                    recipe.steps.retain(|s| s.on_arch(Some(arch)));
                }
                alternate = match crate::lane::compile::select(
                    recipe,
                    b,
                    platform.parse()?,
                    release_cut,
                    judge,
                ) {
                    Ok(alternate) => alternate,
                    Err(error) if error.is::<crate::lane::InvalidSteps>() => {
                        return Ok(Placement::invalid_steps(&rows, addressed, |_| {
                            error.to_string()
                        }));
                    }
                    Err(error) => return Err(error),
                };
            }
            // Like Lane::prepare, the unit runs without path filtering.
            for step in &mut recipe.steps {
                step.paths = None;
            }
            if checks {
                for check in crate::lane::generated_checks(field(b, "purpose")?) {
                    let name = format!("checks-{check}");
                    if b["compile_only"].is_object() && !crate::lane::compile::requested(b, &name) {
                        continue;
                    }
                    if trigger != crate::build::Trigger::Manual
                        || steps.as_ref().is_none_or(|only| only.contains(&name))
                    {
                        generated_checks.push(name);
                    }
                }
            }
        }
        let plan = sdk::Plan {
            purpose: field(b, "purpose")?.into(),
            generated_checks,
            pending_omissions,
            trigger,
            steps,
            measurement: b["measurement"] == true,
            unbased: crate::lane::compare::unbased_request(b),
            provisional: false,
            arch: b["arch"].as_str().map(String::from),
            without: without.map(String::from),
        };
        // The passer may have ruled out the sibling using its own snapshot.
        // Defer to checkout only for a recorded pass to this host.
        let defer_affinity = if let Target::Delivery(here, request, delivery) = target
            && recipe.is_none()
            && own.is_some_and(|host| host != here)
            && request["env"]["host"] == here
        {
            // A retry on the saved host has only the original request on
            // disk. For a new election check the live envelope as well.
            delivery.map(passed_copy).transpose()?.unwrap_or(true)
                && !ready::pinned(h, request).await?
        } else {
            false
        };
        let views = match &recipe {
            Some(recipe) => self.named_views(b, by.sender, recipe, &plan, &rows).await?,
            None => Vec::new(),
        };
        let view = |row: &BuilderRecord| views.iter().find(|v| v.is_of(row)).map(|v| &v.chosen);
        // An away sibling can still serve the recipe when it comes back.
        let can_serve = |row: &BuilderRecord| {
            if let Some(chosen) = view(row) {
                let chosen = chosen.as_ref();
                return chosen.is_ok_and(|(recipe, plan)| sdk::can_serve(recipe, plan, row));
            }
            recipe
                .as_ref()
                .is_none_or(|recipe| sdk::can_serve(recipe, &plan, row))
                || alternate
                    .as_ref()
                    .is_some_and(|r| sdk::can_serve(r, &plan, row))
        };
        let conflicts =
            |row: &BuilderRecord| checks && recipe.as_ref().is_some_and(|r| takes_reserved(r, row));
        if let Target::Moved(None, ..) = target
            && by.author
        {
            // A host without a TEST slot never takes the build, and one that tells nothing may
            // have none. That one is left out only for a host that is fit in all else.
            let fit = |r: &&BuilderRecord| live(r) && can_serve(r);
            let mut fit: Vec<_> = rows.iter().filter(fit).cloned().collect();
            let rooms = self.rooms(h, b, &fit).await?;
            let tests = |r: &BuilderRecord| rooms.get(&r.label).map(|room| room.tests);
            fit.retain(|r| tests(r) != Some(0));
            if !fit.iter().all(conflicts) {
                fit.retain(|r| !conflicts(r));
            }
            prefer_able(&mut fit, &refusing, None);
            if fit.iter().any(|r| tests(r).is_some()) {
                fit.retain(|r| tests(r).is_some());
            }
            if !fit.is_empty() {
                rows.retain(|row| !live(row) || fit.iter().any(|r| r.label == row.label));
            }
        }
        // The sibling does not come first for an author whose steps it refuses or never
        // starts, where a peer does better that the looks below leave in.
        let yields = if let Some(own) = own
            && by.author
        {
            let fit = |r: &&BuilderRecord| live(r) && can_serve(r);
            let mut fit: Vec<_> = rows.iter().filter(fit).cloned().collect();
            if !fit.iter().all(conflicts) {
                fit.retain(|r| !conflicts(r));
            }
            fit.retain(|r| r.label == own || !refusing.contains(&r.label));
            let rooms = self.rooms(h, b, &fit).await?;
            rooms.get(own).is_some_and(|here| {
                (!here.allowed || here.most == 0)
                    && fit
                        .iter()
                        .any(|r| Room::rank(rooms.get(&r.label)) > Room::rank(Some(here)))
            })
        } else {
            false
        };
        let needs_test_slot =
            b["purpose"] == "iterate" && !request::debugger(by.sender.unwrap_or_default(), by.role);
        let mut test_limits = HashMap::new();
        if needs_test_slot
            && !matches!(
                target,
                Target::Pair(..) | Target::Later | Target::Resumed(_)
            )
        {
            let repo = field(b, "repo")?;
            for row in &rows {
                let limit = self.in_force_test_slots(h, &row.label, repo).await?;
                test_limits.insert(row.label.clone(), limit);
            }
        }
        let test_slots = |host: &str| {
            test_limits
                .get(host)
                .copied()
                .unwrap_or(own::TestSlots::InForce(None))
        };
        let has_test_slot = |row: &BuilderRecord| test_slots(&row.label).confirmed();
        let may_have_test_slot = |row: &BuilderRecord| test_slots(&row.label).may_have_slot();
        let keep_own = |own: &str| {
            !needs_test_slot
                || test_slots(own).confirmed()
                || !rows
                    .iter()
                    .any(|r| r.label != own && can_serve(r) && may_have_test_slot(r))
        };
        if let Some(own) = own
            && !defer_affinity
            && !yields
            && keep_own(own)
            && rows.iter().any(|r| r.label == own && can_serve(r))
        {
            rows.retain(|r| r.label == own);
            pin = Some(own.to_owned());
        }
        if let Some(recipe) = &recipe {
            if plan.steps.is_some() || !views.is_empty() {
                // Reject the selection only if no candidate matches it.
                // An eligible CPU on another host still takes precedence.
                let errors = rows
                    .iter()
                    .map(|row| {
                        let (recipe, plan) = match view(row) {
                            Some(Err(why)) => return Some(why.clone()),
                            Some(Ok((recipe, plan))) => (recipe, plan),
                            None => (recipe, &plan),
                        };
                        plan.steps.as_ref()?;
                        match plan.declared_steps(recipe, row.platform, row.arch.as_deref()) {
                            Err(e) => Some(e.to_string()),
                            Ok(steps) => steps
                                .iter()
                                .find(|s| !s.on_arch(row.arch.as_deref()))
                                .map(|s| format!("step {:?} does not run on this CPU", s.name)),
                        }
                    })
                    .collect::<Option<Vec<_>>>();
                if let Some(errors) = errors {
                    return Ok(Placement::invalid_steps(&rows, addressed, |d| {
                        errors[d].clone()
                    }));
                }
            }
            // A live peer that cannot run the recipe must not hide an away reason.
            rows.retain(can_serve);
        }
        if let (Target::Later | Target::Resumed(_), Some(row)) = (&target, rows.first()) {
            return Ok(Placement::Run(row.label.clone()));
        }
        let (mut rows, gone): (Vec<_>, Vec<_>) = rows.into_iter().partition(live);
        if rows.is_empty() {
            return Ok(Placement::away(&gone, &why));
        }
        let pinned_delivery = if let Target::Delivery(here, request, delivery) = target {
            let passed = delivery
                .filter(|m| m.env.host.is_some())
                .map(passed_copy)
                .transpose()?
                .unwrap_or(false);
            !passed && request["env"]["host"] == here && ready::pinned(h, request).await?
        } else {
            false
        };
        // Do not trap an iterate build on a host with 0 TEST slots while
        // another eligible host has one (or has not published its new epoch's
        // figures yet), live or away. A request addressed to this host by the
        // caller keeps its destination, as when naming the host in the body.
        if needs_test_slot && !matches!(target, Target::Pair(..)) && !pinned_delivery {
            // One that refuses the steps of an author hides no other one. A build that moves was
            // accepted before, and nobody refuses it.
            let rooms = match by.author && !matches!(target, Target::Moved(..)) {
                true => self.rooms(h, b, &rows).await?,
                false => BTreeMap::new(),
            };
            let takes = |row: &BuilderRecord| rooms.get(&row.label).is_none_or(|room| room.allowed);
            if rows.iter().any(|r| has_test_slot(r) && takes(r)) {
                rows.retain(|r| has_test_slot(r) && takes(r));
            } else if rows.iter().any(|r| may_have_test_slot(r) && takes(r)) {
                rows.retain(|r| may_have_test_slot(r) && takes(r));
            } else if rows.iter().any(has_test_slot) {
                rows.retain(has_test_slot);
            } else if rows.iter().any(may_have_test_slot) {
                rows.retain(may_have_test_slot);
            } else {
                let away: Vec<_> = gone
                    .iter()
                    .filter(|r| may_have_test_slot(r))
                    .cloned()
                    .collect();
                if !away.is_empty() {
                    return Ok(Placement::away(&away, &why));
                }
            }
        }
        // Prefer a conflict-free plan only among eligible hosts. If none
        // is clean, checkout reports the reserved name. A delivery address
        // must not change that choice during admission or retry.
        let all_conflict = rows.iter().all(conflicts);
        rows.retain(|row| addressed(row) && (all_conflict || !conflicts(row)));
        if rows.is_empty() {
            return Ok(Placement::Unsupported);
        }
        let passed = match target {
            Target::Passed(here) => Some(here),
            _ => None,
        };
        // For a release the inputs come first (below).
        if b["unit"] != "release" {
            prefer_able(&mut rows, &refusing, passed);
        }
        // A peer may have seen SDK requirements we haven't fetched yet.
        // Sibling affinity alone cannot undo its election. Releases still
        // need their required inputs checked even without a recipe.
        if let Target::Claim(owner) = target
            && recipe.is_none()
            && b["unit"] != "release"
            && rows.iter().any(|r| r.label == owner)
        {
            return Ok(Placement::Run(owner.to_owned()));
        }
        if let Target::Passed(here) = target {
            let Some(own) = rows.iter().find(|r| r.label == here).cloned() else {
                return Ok(Placement::Run(here.to_owned()));
            };
            // The passer may know the recipe where this builder does not. Then only one that
            // can run all that this one can is surely fit for the build.
            if recipe.is_none() {
                let sdks = own.sdks.unwrap_or_default();
                rows.retain(|r| {
                    r.label == here
                        || r.platform == own.platform
                            && r.arch == own.arch
                            && r.sdks.as_ref().is_some_and(|has| has.is_superset(&sdks))
                });
            }
        }
        let mut missing = false;
        // Only a choice among several candidates needs the saved load
        // and slot history. In particular, named validation is local.
        if rows.len() > 1 || b["unit"] == "release" {
            let history = self.history(h).await?;
            let saved = values(&history);
            let none = BTreeSet::new();
            // A release is packed where its inputs are. Do not start one that
            // must fail while the only builder with all of them is away.
            if b["unit"] == "release" && !gone.is_empty() {
                let mut all: Vec<_> = rows.iter().chain(&gone).cloned().collect();
                if self.prefer_packages(b, &mut all, &saved, &packages, &none, true)?
                    && !all.iter().any(live)
                {
                    return Ok(Placement::away(&all, &why));
                }
            }
            if b["unit"] == "release" || b["purpose"] == "artifact" && pin.is_none() {
                let coming = match b["unit"] == "release" {
                    // It needs the files themselves.
                    true => none,
                    false => self.coming_packages(h, b, &packages, &saved).await?,
                };
                let affinity = !matches!(target, Target::Passed(_));
                missing =
                    !self.prefer_packages(b, &mut rows, &saved, &packages, &coming, affinity)?;
            }
            // Without the index nobody knows which of them have the inputs.
            let known = |r: &BuilderRecord| {
                let arch = r.arch.as_deref().unwrap_or_default();
                packages[format!("{}-{arch}", r.platform.as_str())].is_object()
            };
            if b["unit"] == "release" && !missing && rows.iter().all(known) {
                prefer_able(&mut rows, &refusing, passed);
            }
            // Keep a still-eligible owner with the best package affinity.
            // Load changes alone must not bounce an election between peers.
            if let Target::Claim(owner) | Target::Passed(owner) = target
                && rows.iter().any(|r| r.label == owner)
            {
                if b["unit"] == "release"
                    && (missing || packages.is_null())
                    && self.awaiting_packages(h, b, &packages, &saved).await?
                {
                    return Ok(Placement::AwaitingPackages(owner.to_owned()));
                }
                return Ok(Placement::Run(owner.to_owned()));
            }
            // Prefer a host with room for this repository. The host rechecks
            // its live limit under the same lock that grants the checkout.
            if rows.len() > 1 && needs_test_slot {
                let repo = field(b, "repo")?;
                let rooms = if by.author {
                    self.rooms(h, b, &rows).await?
                } else {
                    let room = |row: &BuilderRecord| Room {
                        allowed: true,
                        tests: test_slots(&row.label).count(),
                        most: u64::MAX,
                    };
                    let rooms = rows.iter().map(|row| (row.label.clone(), room(row)));
                    rooms.collect()
                };
                let all_used = self.tests_in(h, &history, repo, false).await?;
                let named_used = if by.author {
                    Some(self.tests_in(h, &history, repo, true).await?)
                } else {
                    None
                };
                let rank = |row: &BuilderRecord| {
                    let room = rooms.get(&row.label);
                    let free = |r: &Room| {
                        r.tests > all_used.total(&row.label)
                            && named_used
                                .as_ref()
                                .is_none_or(|used| r.most > used.total(&row.label))
                    };
                    (Room::rank(room), room.is_some_and(free))
                };
                if let Some(best) = rows.iter().map(rank).max() {
                    rows.retain(|row| rank(row) == best);
                }
            }
            for r in saved.into_iter().filter(|r| !accepted::is_unplaced(r)) {
                let Some(row) = rows.iter_mut().find(|row| r["host"] == row.label) else {
                    continue;
                };
                if pending(r) {
                    row.busy = row.busy.saturating_add(1);
                }
                if r["gone"] != true
                    && (pending(r) || judged(r))
                    && let (Some(repo), Some(head)) = (r["repo"].as_str(), r["head"].as_str())
                {
                    row.change_slots
                        .push(ChangeSlot::of(repo, task_issue(r).unwrap_or(0), head));
                }
            }
            if rows.len() > 1 {
                let peer_slots = self.lane.operating.read().peer_slots.clone();
                for row in &mut rows {
                    row.load = resources::load(h, &row.label).await;
                    if row.label == self.lane.cfg.host {
                        let (slots, used, _) = self.slots.counts();
                        row.slots = slots;
                        row.busy = used as u32;
                        continue;
                    }
                    let name = format!("{}{}", resources::IN_FORCE, row.label);
                    if let Ok(Some(doc)) = h.doc_get(&name).await
                        && let Some(epoch) = doc.value["owner"].as_i64()
                        && let Ok(Some(owner)) = h.doc_get(&owner::owner_doc(&row.label)).await
                        && owner.value["epoch"] == epoch
                    {
                        let v = doc.value;
                        if let Some(slots) = v["in_force"]["figures"]["slots"].as_u64() {
                            let reported = slots.clamp(1, u32::MAX.into()) as u32;
                            row.slots = peer_slots
                                .get(&row.label)
                                .map_or(reported, |limit| reported.min((*limit).max(1)));
                        }
                        if let Some(used) = v["used"].as_u64() {
                            row.busy = used.min(u32::MAX.into()) as u32;
                        }
                    }
                }
            }
        }
        // Prefer coverage of both plans. Otherwise place the ordinary PR
        // provisionally, falling back to nightly if only that plan fits.
        // Checkout rechecks the actual plan before any step can execute.
        if let (Some(pr), Some(night)) = (&recipe, alternate) {
            let both =
                |r: &BuilderRecord| sdk::eligible(pr, &plan, r) && sdk::eligible(&night, &plan, r);
            let ordinary = |r: &BuilderRecord| sdk::can_serve(pr, &plan, r);
            if rows.iter().any(both) {
                rows.retain(both);
            } else if rows.iter().any(ordinary) {
                rows.retain(ordinary);
            } else {
                recipe = Some(night);
            }
        }
        let Some(first) = rows.first() else {
            return Ok(Placement::Unsupported);
        };
        let change = ChangeSlot::of(
            field(b, "repo")?,
            task.or_else(|| b["issue"].as_u64()).unwrap_or(0),
            field(b, "head")?,
        );
        let selected = if rows
            .iter()
            .all(|r| r.platform == first.platform && r.arch == first.arch)
        {
            let (recipe, mut plan) = match view(first) {
                Some(Ok((recipe, plan))) => (Some(recipe), plan.clone()),
                _ => (recipe.as_ref(), plan),
            };
            plan.arch.clone_from(&first.arch);
            let needs = recipe
                .map(|recipe| sdk::sdk_needs(recipe, first.platform, &plan))
                .unwrap_or_default();
            choose_serving(&rows, first.platform, pin.as_deref(), Some(&change), &needs)
                .ok()
                .flatten()
                .map(|r| r.label)
        } else {
            let covers = |row: &BuilderRecord| match (view(row), &recipe) {
                (Some(Ok((recipe, plan))), _) => sdk::coverage(recipe, plan, row),
                (Some(Err(_)), _) => None,
                (None, Some(recipe)) => sdk::coverage(recipe, &plan, row),
                (None, None) => Some(sdk::Coverage::Unknown),
            };
            sdk::ranked_by(&rows, covers, Some(&change)).map(|r| r.label.clone())
        };
        Ok(match selected {
            Some(host) if missing => Placement::MissingInputs(host),
            Some(host) => Placement::Run(host),
            None => Placement::Unsupported,
        })
    }

    /// The checkout has already resolved release paths and step triggers.
    /// Ignore receipt-only rows and keep the current host whenever it fits.
    pub(super) async fn checked_compile_host(
        &self,
        h: &dyn Hub,
        r: &Value,
        recipe: &crate::Recipe,
        steps: &BTreeMap<String, crate::selection::StepPlan>,
    ) -> Result<Option<String>> {
        let b = asked_body(&r["asked"]);
        let mut actual = recipe.clone();
        actual
            .steps
            .retain(|s| steps.get(&s.name).is_none_or(|p| !p.is_skipped()));
        for step in &mut actual.steps {
            step.on = None;
            step.paths = None;
        }
        // Compile selection already rejected any omitted producer.
        actual.left_out.clear();
        let plan = sdk::Plan {
            purpose: "gate".into(),
            trigger: request::trigger(b),
            arch: Some(self.lane.arch.clone()),
            without: r["without"].as_str().map(String::from),
            ..Default::default()
        };
        let platform = self.lane.exec.platform();
        let needs = sdk::sdk_needs(&actual, platform, &plan);
        let local: BTreeSet<_> = self.lane.exec.sdk_names().into_iter().collect();
        if needs.hard.is_subset(&local) {
            return Ok(None);
        }
        ensure!(
            b["for"].is_null() && !ready::pinned(h, &r["asked"]["request"]).await?,
            "pinned builder lacks SDKs for the checked-out gate plan"
        );
        let (mut rows, _, refusing) = self.inventory(h, &Target::Request(None)).await?;
        rows.retain(|row| {
            row.reachable
                && row.platform == platform
                && row.label != self.lane.cfg.host
                && !absent::sdk_mismatch(r, &row.label)
                && sdk::eligible(&actual, &plan, row)
        });
        prefer_able(&mut rows, &refusing, None);
        let host = choose_serving(&rows, platform, None, None, &needs)
            .map_err(anyhow::Error::msg)?
            .context("no builder has the SDKs for the checked-out gate plan")?;
        Ok(Some(host.label))
    }

    /// Keep the rows with the most of the packages. `coming`: the pending builds of other
    /// commits that make one of them. Their builder counts as having it, so that one host
    /// has all the packages of consecutive commits for the release. `affinity`: of rows with
    /// equally many, keep those with the most built at the commit of `b` itself.
    fn prefer_packages(
        &self,
        b: &Value,
        rows: &mut Vec<BuilderRecord>,
        saved: &[&Value],
        packages: &Value,
        coming: &BTreeSet<String>,
        affinity: bool,
    ) -> Result<bool> {
        let head = field(b, "head")?;
        // Keep artifacts together, but never guess a release's inputs
        // from unrelated builds or their relative age.
        let release = b["unit"] == "release";
        let mut scores = HashMap::new();
        for row in rows.iter() {
            let os = row.platform.as_str();
            let arch = row.arch.as_deref().context("missing arch")?;
            let required = packages[format!("{os}-{arch}")].as_object();
            if release && required.is_none() {
                // Checkout resolves a gate whose merge could not be read.
                return Ok(true);
            }
            let mut current = BTreeSet::new();
            let mut available = BTreeSet::new();
            for v in saved {
                let Some(unit) = v["unit"].as_str() else {
                    continue;
                };
                if unit == "release" || required.is_some_and(|m| !m.contains_key(unit)) {
                    continue;
                }
                if required
                    .is_none_or(|m| v["version"].is_string() && m.get(unit) == Some(&v["version"]))
                    && package_available(saved.iter().copied(), v, b, &row.label, os, arch)
                    && (if row.label == self.lane.cfg.host {
                        self.has_package(work(v))
                    } else {
                        v["package_present"] == true
                    })
                {
                    available.insert(unit);
                    if v["head"] == head {
                        current.insert(unit);
                    }
                } else if !release
                    && v["purpose"] == "artifact"
                    && pending(v)
                    && v["repo"] == b["repo"]
                    && v["host"] == row.label
                    && v["head"] == head
                    && v["platform"] == os
                    && v["arch"] == arch
                    && v["without"].is_null()
                {
                    current.insert(unit);
                } else if v["host"] == row.label
                    && v["platform"] == os
                    && v["arch"] == arch
                    && v["id"].as_str().is_some_and(|id| coming.contains(id))
                {
                    available.insert(unit);
                }
            }
            if release {
                if required.is_some_and(|m| available.len() == m.len()) {
                    scores.insert(row.label.clone(), (0, 0));
                }
                continue;
            }
            if required.is_none() {
                // Unrelated historical artifacts must not override the load policy.
                available.clear();
            }
            let all = current.union(&available).count();
            let same = if affinity { current.len() } else { 0 };
            scores.insert(row.label.clone(), (all, same));
        }
        let Some(best) = scores.values().copied().max() else {
            return Ok(false);
        };
        rows.retain(|r| scores.get(&r.label).copied() == Some(best));
        Ok(true)
    }

    pub(super) async fn route(&self, h: &dyn Hub, m: &Message) -> Result<Option<String>> {
        self.check_identity(h)?;
        if matches!(
            m.env.kind.as_str(),
            "req.builder.release-pack" | "req.builder.gate" | "req.builder.program"
        ) {
            return Ok(m.env.host.clone());
        }
        let id = field(&m.body, "id")?;
        crate::build::check_build_id(id)?;
        if m.env.kind == "req.builder.run" {
            if let Some(existing) = h.doc_get(&key(id)).await? {
                // Every builder can answer for one without a place.
                let host = field(&existing.value, "host")?;
                return Ok((!accepted::is_unplaced(&existing.value)).then(|| host.into()));
            }
            // Accepted here and placed later ([`Worker::accept_ready`]).
            if self.place_ready(h, m, &m.to_json()).await? {
                return Ok(None);
            }
            let task = m
                .env
                .about
                .as_ref()
                .and_then(|about| about.issue.or(about.pr));
            return self
                .select_plan(
                    h,
                    &m.body,
                    By::of(&m.to_json()),
                    Target::Request(None),
                    None,
                    task,
                )
                .await
                .map(Placement::host);
        }
        if m.env.kind == "req.builder.again" {
            let first = first_asked(h, m).await?;
            let retry = next_id(first.as_ref().unwrap_or(m), "again");
            if let Some(existing) = h.doc_get(&key(&retry)).await? {
                let host = field(&existing.value, "host")?;
                return Ok((!accepted::is_unplaced(&existing.value)).then(|| host.into()));
            }
            let old = get(h, id).await?.value;
            if old["replaced"]["ready_run"].is_string() {
                return Ok(None);
            }
            if self.placed_anew(h, &old).await? {
                let ask = &old["asked"];
                if self.place_ready(h, m, &ask["request"]).await? {
                    return Ok(None);
                }
                return self
                    .select_plan(
                        h,
                        asked_body(ask),
                        By::of(&ask["request"]),
                        Target::Request(None),
                        old["without"].as_str(),
                        task_issue(&old),
                    )
                    .await
                    .map(Placement::host);
            }
        }
        // Its builder cannot answer: refuse it here, with the reason.
        let reads = alive::only_reads(&m.env.kind);
        if self.owner_away(h, id, reads).await?.is_some() {
            return Ok(None);
        }
        Ok(Some(saved_host(h, id, true).await?))
    }

    pub(super) async fn admit_request(
        &self,
        h: &dyn Hub,
        m: &Message,
        r: &mut Value,
    ) -> Result<()> {
        let Some(here) = h.host() else { return Ok(()) };
        self.refresh_inputs(h, &m.body).await?;
        let request = m.to_json();
        let by = By::of(&request);
        let local = self
            .select_plan(
                h,
                &m.body,
                by,
                Target::Delivery(here, &r["asked"]["request"], Some(m)),
                None,
                None,
            )
            .await?;
        if matches!(local, Placement::Run(_)) {
            if let Some(host) = self.better_host(h, m).await? {
                bail!(
                    "{host} has more of the packages of this commit by now: ask for a new \
                     build, with `--host {host}` to name it"
                );
            }
            return Ok(());
        }
        // Do not turn a stale or misaddressed delivery into a durable
        // result if another destination could execute the request.
        let global = self
            .select_plan(h, &m.body, by, Target::Request(None), None, None)
            .await?;
        // A forwarded main retry carries a transport host. Admission has
        // already restored the operator's original destination in the record.
        let unaddressed = if m.body["purpose"] == "main" {
            r["asked"]["request"]["env"]["host"].is_null()
        } else {
            m.env.host.is_none()
        };
        match (local, global) {
            (Placement::MissingInputs(_), Placement::MissingInputs(_)) => {
                not_run(h, r, MISSING_INPUT, None)
            }
            (Placement::InvalidSteps(_, reason), Placement::InvalidSteps(..)) => {
                not_run(h, r, &reason, Some("invalid-request"))
            }
            (_, Placement::Unsupported) if unaddressed => self.end_unsupported(h, r).await?,
            (_, Placement::Away(builder, reason)) if unaddressed => away(h, r, &builder, &reason),
            _ => bail!(NOT_ELIGIBLE),
        }
        Ok(())
    }

    /// The builder that now has more of the packages that the artifact request `m` goes
    /// with, if the kit passed `m` here. A tie stays here, and so does a request whose asker
    /// named this builder. The kit passes a request once, so the asker has to ask again. The
    /// passer may choose by other data each time: only naming the host is sure to end that.
    async fn better_host(&self, h: &dyn Hub, m: &Message) -> Result<Option<String>> {
        let (b, here) = (&m.body, self.lane.cfg.host.as_str());
        if b["purpose"] != "artifact" {
            return Ok(None);
        }
        // The kit's record of where a shared request went (`kit/README.md`).
        let route = format!("doc.builder.request-host.{}.{}", m.env.kind, m.env.id);
        let route = h.doc_get(&route).await?;
        if !route.is_some_and(|d| d.value["passed"] == true) {
            return Ok(None);
        }
        let by = By {
            sender: Some(&m.env.sender),
            role: m.env.role.as_deref(),
            author: false,
        };
        let plan = self.select_plan(h, b, by, Target::Passed(here), None, None);
        Ok(plan.await?.host().filter(|host| host != here))
    }

    /// [`unsupported`]. The reason names each builder that would do but is retired, with
    /// the way to have it back.
    pub(super) async fn end_unsupported(&self, h: &dyn Hub, r: &mut Value) -> Result<()> {
        let cfg = &self.lane.cfg;
        let asked = &r["asked"];
        let (body, by) = (asked_body(asked), By::of(&asked["request"]));
        let mut why = "no eligible builder".to_owned();
        for host in cfg.peers.keys().chain([&cfg.host]) {
            if control(h, host).await? != "retired" {
                continue;
            }
            let (target, without) = (Target::Resumed(host), r["without"].as_str());
            let plan = self.select_plan(h, body, by, target, without, None);
            if matches!(plan.await?, Placement::Run(_)) {
                why.push_str(&format!(
                    "; {host} is retired: `hgl-ai build override resume {host} --reason TEXT`"
                ));
            }
        }
        unsupported(h, r);
        r["reason"] = crate::build::not_run_reason(&why).into();
        Ok(())
    }

    pub(super) async fn validate_local(
        &self,
        h: &dyn Hub,
        asked: &Value,
        without: Option<&str>,
        retry: Option<&Message>,
    ) -> Result<()> {
        if let Some(here) = h.host() {
            self.refresh_inputs(h, asked_body(asked)).await?;
            let delivery = retry.map(Message::to_json);
            let request = delivery.as_ref().unwrap_or(&asked["request"]);
            let selected = self
                .select_plan(
                    h,
                    asked_body(asked),
                    By::of(&asked["request"]),
                    Target::Delivery(here, request, retry),
                    without,
                    None,
                )
                .await?;
            match selected {
                Placement::Run(_) => {}
                Placement::Away(_, reason) => bail!(reason),
                _ => bail!(NOT_ELIGIBLE),
            }
        }
        Ok(())
    }
}
