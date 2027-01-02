//! The decision can follow the landing before its artifact builds end.
//! Join both halves by the landing's place. A closed task has no builds to wait for.
//! The same row remembers a place held for unpushed work across a restart.
use super::*;

pub(crate) const CLAIMS: &str = "doc.builder.artifact-owner.";
pub(super) const WAKE: &str = "doc.builder.artifact-change";

const CLAIMS_CHECK: &str = "artifact claims";

/// Let `host` have `claim`, before the claim is written again. For the host that has it
/// already, `since` keeps when it got it: the hub's time of the document is that of the
/// last write.
pub(super) fn assign(claim: &mut Doc, host: &str) {
    if claim.value["host"] != host {
        claim.value["host"] = host.into();
        claim.value["since"] = Value::Null;
    } else if claim.value["since"].is_null() {
        claim.value["since"] = json!(claim.created);
    }
}

/// Since when the host of `claim` has it.
fn assigned(claim: &Doc) -> hgl_ai_kit::Time {
    serde_json::from_value(claim.value["since"].clone()).unwrap_or(claim.created)
}

/// Whether `build`, the record under the ID of `claim`, is the build of that claim. Another
/// build can have the ID.
pub(super) fn is_build_of(build: &Value, claim: &Value) -> bool {
    ["asked", "landing"].iter().all(|k| build[*k] == claim[*k])
}

/// What [`Worker::watch_claims`] keeps from one look to the next. Its copies of the claims
/// and the builds are its own: a look that hangs with the worker's must not hold this one.
#[derive(Default)]
pub(super) struct ClaimAges {
    claims: Option<hgl_ai_kit::Held>,
    builds: Option<hgl_ai_kit::Held>,
    /// The late claims that the log has.
    told: BTreeSet<String>,
}

/// The documents under `prefix` now, by the copy in `held`, which the first call makes.
async fn newest(
    held: &mut Option<hgl_ai_kit::Held>,
    h: &dyn Hub,
    prefix: &str,
) -> Result<hgl_ai_kit::HeldDocs> {
    let held = match held {
        Some(held) => held,
        none => none.insert(h.doc_hold(prefix).await?),
    };
    Ok(held.newest().await?)
}

/// The election of a builder for the landed artifact `id`.
pub(crate) fn claim_doc(id: &str) -> String {
    format!("{CLAIMS}{id}")
}

// Cleanup belongs to a place on one host. The list it waits for is the
// entire landing on every host, including builds not submitted yet.
fn prefix(h: &dyn Hub) -> String {
    match h.host() {
        Some(host) => format!("doc.builder.retire.{host}."),
        None => "doc.builder.landing.".into(),
    }
}
pub(super) fn landing(h: &dyn Hub, repo: &str, issue: u64) -> String {
    format!("{}{repo}.{issue}", prefix(h))
}

/// Any event names EVT to the hub.
pub(super) const EVT: &str = "evt.coordinator.decision";

/// The cursor covers only openings visible when the scan began. A build may
/// save its opening long after sampling EVT in `note_opening`.
pub(super) struct EndScan {
    evt: hgl_ai_kit::Time,
    through: u64,
    openings: BTreeSet<(String, u64, String, u64)>,
}

pub(super) const REMADE: &str = "EVT was made again after the end";
const LOST: &str = "a landing is no longer in EVT, and its artifacts are not on record";
const UNDATED: &str = "an earlier builder recorded the end, without the event of it";
/// The present opening of the place is none of those on record.
pub(super) const UNOPENED: &str = "no build has on record that the place was opened before the end";

/// When EVT was made. Places of the EVT of another time do not compare with its own.
pub(super) async fn evt_made(h: &dyn Hub) -> Result<hgl_ai_kit::Time> {
    Ok(h.stream_state(EVT).await?.created)
}

/// The event that ended a task, which is not the decision that tells of it: that one can come
/// after the task was opened again. All that the end may touch is judged by these three, which
/// the first write of the row fixes, so a retry reaches nothing that is later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ending {
    /// Its place in EVT.
    pub seq: u64,
    /// When that EVT was made.
    pub evt: hgl_ai_kit::Time,
    /// When the hub took it.
    pub at: hgl_ai_kit::Time,
}

/// How far EVT was when the build `r` was asked for, and when that EVT was made. A build from
/// before builders kept this has none.
fn admitted(r: &Value) -> Option<(hgl_ai_kit::Time, u64)> {
    let evt = serde_json::from_value(r["admitted"]["evt"].clone()).ok()?;
    Some((evt, r["admitted"]["seen"].as_u64()?))
}

/// The life of its task that the build `r` names.
fn life(r: &Value) -> Option<u64> {
    asked_body(&r["asked"])["life"].as_u64()
}

impl Ending {
    /// `None` also for the row of an earlier builder, which kept the decision's place.
    fn of(row: &Value) -> Option<Self> {
        let time = |k: &str| serde_json::from_value(row[k].clone()).ok();
        Some(Self {
            seq: row["ended_seq"].as_u64().filter(|_| row["ended"] == true)?,
            evt: time("ended_evt")?,
            at: time("ended_at")?,
        })
    }

    /// The half of a row that the decision with the id `by` gives.
    pub(crate) fn part(&self, by: &str) -> Value {
        json!({"ended":true,"ended_seq":self.seq,"ended_evt":self.evt,"ended_at":self.at,
            "ended_by":by})
    }

    /// Whether the build of the record `doc` was asked for before this end. `None`: nothing
    /// tells, as its builder kept only its own clock's time and has written the record since.
    pub(super) fn ends(&self, doc: &Doc) -> Option<bool> {
        // The hub dates both.
        let before = || (doc.created < self.at).then_some(true);
        self.ends_stamped(&doc.value).or_else(before)
    }

    /// The same by the build's own place in the order of EVT.
    fn ends_stamped(&self, r: &Value) -> Option<bool> {
        let (evt, seen) = admitted(r)?;
        let earlier = seen < self.seq && life(r).is_none_or(|life| life < self.seq);
        Some(evt < self.evt || evt == self.evt && earlier)
    }

    /// Whether the opening on record was there before this end.
    fn follows(&self, opening: &Value) -> bool {
        opening_seen(opening, self.evt).is_some_and(|seen| seen < self.seq)
    }
}

/// How far this EVT had come once tree had named the opening. An opening from
/// an earlier EVT predates every event in this one.
fn opening_seen(opening: &Value, evt: hgl_ai_kit::Time) -> Option<u64> {
    let made: hgl_ai_kit::Time = serde_json::from_value(opening["evt"].clone()).ok()?;
    match made.cmp(&evt) {
        std::cmp::Ordering::Less => Some(0),
        std::cmp::Ordering::Equal => opening["seen"].as_u64(),
        std::cmp::Ordering::Greater => None,
    }
}

/// Whether `event` is the end of the task that the decision `m` tells of. `pulls`: the PRs
/// that builds of the task name. A PR lands once at a head, so a landing with those of the
/// decision is the one that it means, in whichever EVT. A closure can come again.
fn is_end(event: &Message, m: &Message, (repo, issue): (&str, u64), pulls: &BTreeSet<u64>) -> bool {
    let (Some(about), Some(told)) = (event.env.about.as_ref(), m.env.about.as_ref()) else {
        return false;
    };
    if about.repo.as_deref() != Some(repo) {
        return false;
    }
    let landed = m.body["action"] == "landed";
    let what = event.body["kind"].as_str().unwrap_or_default();
    match event.env.kind.as_str() {
        "evt.lander.landed" => {
            let named = about.issue.is_none_or(|named| named == issue);
            let same = about.head.is_some() && about.head == told.head && about.pr == told.pr;
            landed && same && named && (about.pr.is_some() || about.issue.is_some())
        }
        "evt.forge.issue" => !landed && what == "issue-closed" && event.body["number"] == issue,
        "evt.forge.pr" => {
            let over = ["pull-request-closed", "pull-request-merged"].contains(&what);
            let ours = |pr| pr == issue || pulls.contains(&pr);
            !landed && over && about.pr.is_some_and(ours)
        }
        _ => false,
    }
}

/// Whether the closure `end` is the one that a legacy decision names by its place
/// alone. A decision that was saved before EVT was made again can come after, when another
/// closure of the task has the place, which ended nothing while a PR was open. Only an end of
/// the same EVT that was told before, at a lower place than `told`, shows that this is none: the
/// coordinator tells of each end before the task can have another, so it saved this one in the
/// same EVT too. The order in which the two come here shows nothing, as a delivery that was set
/// aside comes later. An end that is no later than the one in `row` needs no proof: it changes
/// nothing. The age of the builder's bucket shows nothing, as that can be made again too.
fn is_of_today(row: Option<&Doc>, end: &Ending, told: u64) -> bool {
    row.is_some_and(|row| {
        let before = row.value["ended_told"].as_u64();
        Ending::of(&row.value).is_some_and(|had| {
            had.evt == end.evt && (end.seq <= had.seq || before.is_some_and(|before| before < told))
        })
    })
}

/// Until when the end in `row` had come, by the hub. An earlier builder kept no EVT with it, so
/// this is the last write of its row, as found before this builder wrote to it.
fn ended_before(row: &Doc) -> hgl_ai_kit::Time {
    let kept = serde_json::from_value(row.value["ended_before"].clone());
    kept.unwrap_or(row.created)
}

/// Keep [`ended_before`] in the row, which is to be written again.
fn keep_date(row: &mut Doc) {
    if row.value["ended"] == true && Ending::of(&row.value).is_none() {
        row.value["ended_before"] = json!(ended_before(row));
    }
}

/// Only an explicit list can prove that no artifact build is due.
fn no_artifacts(body: &Value) -> bool {
    body["units"].as_array().is_some_and(|units| {
        units.iter().all(|unit| {
            let (Some(name), Some(platforms)) =
                (unit["unit"].as_str(), unit["platforms"].as_array())
            else {
                return false;
            };
            platforms.is_empty() || crate::unit::is_area(name)
        })
    })
}

/// Only an applied end decision can authorize cleanup, on replay as on delivery.
pub(super) fn is_end_decision(m: &Message) -> bool {
    m.env.kind == EVT
        && m.env.v == 2
        && m.body["state"] == "applied"
        && matches!(m.body["action"].as_str(), Some("landed" | "closed"))
}

/// The verified trigger and, for a landing, the number under which its artifacts are kept.
struct Verified {
    end: Ending,
    number: Option<u64>,
    empty: bool,
}

async fn ending(
    h: &dyn Hub,
    m: &Message,
    task: (&str, u64),
    pulls: &BTreeSet<u64>,
) -> Result<std::result::Result<Verified, &'static str>> {
    let Some(seq) = m.body["trigger"].as_u64().filter(|seq| *seq > 0) else {
        return Ok(Err("the decision names no event that ended the task"));
    };
    let evt = evt_made(h).await?;
    if let Some(stamp) = m.body.get("trigger_evt_created")
        && serde_json::from_value::<hgl_ai_kit::Time>(stamp.clone()).ok() != Some(evt)
    {
        return Ok(Err("the decision names a different or invalid EVT"));
    }
    let told = m.accepted_at();
    if seq >= m.place.seq || told.is_some_and(|told| told < evt) {
        return Ok(Err("the event that ended the task is of an earlier EVT"));
    }
    let place = hgl_ai_kit::Place::new(&m.place.stream, seq);
    let Some(event) = h.read_at(&place).await? else {
        return Ok(Err("the event that ended the task is no longer in EVT"));
    };
    let at = event.accepted_at().context("an event without its time")?;
    ensure!(
        at >= evt && told.is_none_or(|told| at <= told),
        "EVT was made again meanwhile"
    );
    if !is_end(&event, m, task, pulls) {
        return Ok(Err(
            "the event that the decision names did not end the task",
        ));
    }
    let about = event.env.about.as_ref();
    let number = about.and_then(|about| about.issue.or(about.pr));
    Ok(Ok(Verified {
        end: Ending { seq, evt, at },
        number,
        empty: no_artifacts(&event.body),
    }))
}

fn warn_left(place: &str, why: &str) {
    tracing::warn!(%place, %why, "the place of an ended task stays until \
        `hgl-ai build override tree-remove {place} --reason TEXT`");
}

enum Cleanup {
    Waiting,
    Settled,
}

// Later landing halves can change the row without changing the end that
// asked the operator for salvage.
fn salvage_of(row: &Value) -> Value {
    if row["waiting_for_salvage"] != true && !row["left"].is_string() {
        return Value::Null;
    }
    // Only a proven end can select builds by EVT. Keep this decision in
    // the plan because journalling the removal clears left_by.
    let known = row["left_by"].is_null() && Ending::of(row).is_some();
    json!({"known":known,"evt":row["ended_evt"],"seq":row["ended_seq"],"by":row["ended_by"],
        "left":row["left"],"left_by":row["left_by"],"waiting":row["waiting_for_salvage"]})
}

/// Whether the cleanup by `row` is over, or waits for the operator.
pub(super) fn settled(row: &Value) -> bool {
    row["done"] == true || row["waiting_for_salvage"] == true || row["left"].is_string()
}

/// `row` with `part`: a landing, an end, or a decision that proves no end. `None`: it says
/// nothing new. A landing and its end belong together by their place in EVT, in either order.
/// So the end of a later life waits for the builds of its own landing, and for the landings
/// before it (`earlier`) that are not worked off, also while their builds are not known.
fn joined(mut row: Value, part: &Value) -> Result<Option<Value>> {
    let had = Ending::of(&row);
    let open = row["ended"] == true && !settled(&row);
    if part["left"].is_string() {
        let by = &part["left_by"];
        if open || row["waiting_for_salvage"] == true || row["ended_by"] == *by {
            return Ok(None);
        }
        if row["left_by"] == *by {
            return Ok(None);
        }
        let row = row.as_object_mut().context("bad landing record")?;
        row.remove("done");
        row.extend(part.as_object().context("bad decision")?.clone());
    } else if part["ended"] == true {
        let end = Ending::of(part).context("bad end")?;
        if had.is_some_and(|had| had.evt == end.evt && end.seq <= had.seq) {
            return Ok(None);
        }
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let mut next = part.clone();
        next["repo"] = row["repo"].clone();
        next["issue"] = row["issue"].clone();
        let mut landings = list(&row["landings"]);
        landings.retain(|l| l["evt"] == json!(end.evt));
        let of = |l: &Value| l["seq"].as_u64().cmp(&Some(end.seq));
        if next["builds"].is_null()
            && let Some(own) = landings.iter().find(|l| of(l).is_eq())
        {
            next["builds"] = own["builds"].clone();
        }
        // Their own end has not come, or never does.
        let mut earlier = landings.clone();
        earlier.retain(|l| of(l).is_lt());
        landings.retain(|l| of(l).is_gt());
        if open {
            earlier.extend(list(&row["earlier"]));
            earlier.push(own_landing(&row));
        } else if row["ended"].is_null() && row["builds"].is_array() {
            // Kept by an earlier builder without its place. It can be this end's own.
            earlier.push(json!({"builds":row["builds"]}));
        }
        earlier.retain(|l| l["seq"].is_null() || l["builds"] != json!([]));
        if !landings.is_empty() {
            next["landings"] = landings.into();
        }
        if !earlier.is_empty() {
            next["earlier"] = earlier.into();
        }
        row = next;
    } else {
        let (seq, evt) = (&part["landed_seq"], &part["landed_evt"]);
        let own = had.filter(|had| json!(had.evt) == *evt);
        if let Some(end) = own.filter(|end| seq.as_u64() <= Some(end.seq)) {
            let builds = part["builds"].clone();
            if *seq == end.seq {
                if row["builds"].is_array() {
                    return Ok(None);
                }
                row["builds"] = builds;
                return Ok(Some(row));
            }
            let mut earlier = row["earlier"].as_array().cloned().unwrap_or_default();
            match earlier
                .iter_mut()
                .find(|l| l["seq"] == *seq && l["evt"] == *evt)
            {
                Some(known) if known["builds"].is_array() => return Ok(None),
                Some(known) => known["builds"] = builds,
                // Its own end comes too late to have the place, which still has to wait.
                None if open && builds != json!([]) => {
                    earlier.push(json!({"seq":seq,"evt":evt,"builds":builds}));
                }
                None => return Ok(None),
            }
            row["earlier"] = earlier.into();
            return Ok(Some(row));
        }
        let mut landings = row["landings"].as_array().cloned().unwrap_or_default();
        landings.retain(|l| l["evt"] == *evt);
        if landings.iter().any(|l| l["seq"] == *seq) {
            return Ok(None);
        }
        landings.push(json!({"seq":seq,"evt":evt,"builds":part["builds"]}));
        row["landings"] = landings.into();
    }
    Ok(Some(row))
}

/// The landing whose end `row` keeps: its place, the number that its builds have, if that is
/// not the issue's, and the builds once they are known.
fn own_landing(row: &Value) -> Value {
    json!({"seq":row["ended_seq"],"evt":row["ended_evt"],"landed_as":row["landed_as"],
        "builds":row["builds"]})
}

/// The records of the builds of a task, on every host.
pub(super) fn docs_of<'a>(
    history: &'a hgl_ai_kit::HeldDocs,
    repo: &str,
    issue: u64,
) -> Vec<&'a Doc> {
    let docs = history.values().map(|doc| &**doc);
    docs.filter(|doc| doc.value["repo"] == repo && task_issue(&doc.value) == Some(issue))
        .collect()
}

/// By this the openings on record are in order.
pub(super) fn opened(o: &Value) -> (Option<hgl_ai_kit::Time>, Option<u64>) {
    let evt = serde_json::from_value(o["evt"].clone()).ok();
    (evt, o["seen"].as_u64())
}

/// The openings of the place that the task had on `host`, by the records `docs` of its
/// builds: those from before `end`, the newest first, and whether a build that had the place
/// has none of them on record. That is one of `over`, which `end` ends, or one that nothing
/// dates.
pub(super) fn openings(
    docs: &[&Doc],
    host: &str,
    end: &Ending,
    over: &BTreeSet<String>,
) -> (Vec<String>, bool) {
    let mut before: Vec<_> = docs
        .iter()
        .map(|doc| &doc.value["openings"][host])
        .filter(|opening| opening["id"].is_string() && end.follows(opening))
        .collect();
    before.sort_by_key(|o| std::cmp::Reverse(opened(o)));
    let mut ids: Vec<String> = Vec::new();
    for id in before.iter().filter_map(|o| o["id"].as_str()) {
        if !ids.iter().any(|known| known == id) {
            ids.push(id.into());
        }
    }
    let unproven = docs.iter().any(|doc| {
        let r = &doc.value;
        let ended = r["id"].as_str().is_some_and(|id| over.contains(id));
        if r["gone"] == true || !ended && end.ends(doc) == Some(false) {
            return false;
        }
        match r["openings"][host]["id"].as_str() {
            Some(id) => !ids.iter().any(|known| known == id),
            None => r["host"] == host && (judged(r) || !r["taking_tree"].is_null()),
        }
    });
    (ids, unproven)
}

/// The build that is to replace an input of a release.
pub(super) struct Replacement {
    pub(super) id: String,
    /// While it has no record of its own: the document that saved it, and the build.
    saved: Option<(String, Value)>,
}

fn by_id<'a>(rows: impl Iterator<Item = &'a Value>) -> HashMap<&'a str, &'a Value> {
    let mut index = HashMap::with_capacity(rows.size_hint().0);
    for row in rows {
        if let Some(id) = row["id"].as_str() {
            index.insert(id, row);
        }
    }
    index
}

/// The replacement that `r` has saved, while no record is that build.
/// The pointer is written first, and another build can have taken its ID.
fn unsubmitted<'a>(r: &'a Value, index: &HashMap<&str, &Value>) -> Option<&'a Value> {
    let by = r["replaced"]["by"].as_str()?;
    let next = &r["replacement"];
    let host = next["host"].as_str()?;
    (!index.get(by).is_some_and(|row| same_build(row, next, host))).then_some(next)
}

/// A fresh build marks the work, which can be a gate that this build reused.
fn marked<'a>(row: &'a Value, index: &HashMap<&str, &'a Value>) -> Option<&'a Value> {
    if row["replaced"]["by"].is_string() {
        return Some(row);
    }
    let source = row["reused"]["from"].as_str()?;
    index
        .get(source)
        .copied()
        .filter(|v| v["replaced"]["by"].is_string())
}

fn same_target(r: &Value, other: &Value) -> bool {
    ["repo", "unit", "platform", "arch"]
        .iter()
        .all(|k| r[*k] == other[*k])
}

/// Whether a landing alone asked for the packaging build `r`. An explicit retry or `fresh` is
/// somebody's own ask, also deploy's for a roll.
pub(super) fn only_landed(r: &Value) -> bool {
    r["purpose"] == "artifact"
        && r["landing"].is_u64()
        && r["retry_of"].is_null()
        && r["replaces"].is_null()
}

/// Whether the landing of `next` can take the place of that of `r`.
pub(super) fn rivals(next: &Value, r: &Value) -> bool {
    only_landed(next) && only_landed(r) && same_target(r, next)
}

pub(super) fn replaced_reason(by: &str) -> String {
    format!("newer landing in build {by}")
}

/// Compare original landing deliveries, never the issue numbers, build ID
/// suffixes or the order in which builders happened to resume their queues.
pub(super) fn newer<'a>(r: &Value, rows: impl Iterator<Item = &'a Value>) -> Option<&'a str> {
    // Before landing_seq was recorded, only the second of the event
    // survives in next_id. Never break a tie by its random-looking suffix.
    let stamp = r["id"].as_str()?.get(..15)?;
    let later = |next: &Value| match (r["landing_seq"].as_u64(), next["landing_seq"].as_u64()) {
        (Some(a), Some(b)) => b > a,
        _ => next["id"]
            .as_str()
            .and_then(|id| id.get(..15))
            .is_some_and(|t| t > stamp),
    };
    rows.filter(|next| rivals(next, r) && later(next) && next["status"] != "not-run")
        .max_by_key(|next| next["landing_seq"].as_u64())
        .and_then(|next| next["id"].as_str())
}

pub(super) enum UnitTurn {
    Start,
    Wait(String),
    Superseded(String),
}

pub(super) fn starting_or_running(r: &Value) -> bool {
    r["status"] == "running" || r["status"] == "queued" && r["starting_unit"] == true
}

impl Worker {
    async fn claims(&self, h: &dyn Hub) -> Result<hgl_ai_kit::HeldDocs> {
        let held = self
            .artifact_claims
            .get_or_try_init(|| h.doc_hold(CLAIMS))
            .await?;
        Ok(held.newest().await?)
    }

    /// The claims for this host whose build has no record yet, by the ID of the build.
    async fn untaken(&self, h: &dyn Hub) -> Result<Vec<String>> {
        let claims = self.claims(h).await?;
        // Second, so that a claim that was just taken has its record here.
        let history = self.history(h).await?;
        let ids = claims.iter().filter_map(|(name, claim)| {
            let id = name.strip_prefix(CLAIMS)?;
            let own = claim.value["host"] == self.lane.cfg.host;
            (own && !history.contains_key(&key(id))).then(|| id.to_owned())
        });
        Ok(ids.collect())
    }

    /// Take the claims that another builder made for this one, and try again those that
    /// this one could not submit. The landing event may come here much later: a builder
    /// that has just joined first reads all earlier events (hgl-ai#6591).
    pub(super) async fn take_claims(&self, h: Bus) -> Result<()> {
        match self.untaken(h.as_ref()).await {
            Ok(ids) => {
                let names = ids.iter().map(|id| claim_doc(id));
                self.unsubmitted.lock().unwrap().extend(names);
            }
            Err(error) => tracing::warn!(%error, "listing the artifact claims needs retry"),
        }
        self.resume_artifacts(h, false).await
    }

    /// Look through the claims from time to time: the hub can lose no claim, but a wake can
    /// be missed.
    pub(super) async fn look_at_claims(&self, h: &Bus) {
        if h.host().is_none() {
            return std::future::pending().await;
        }
        loop {
            let waits = &self.lane.cfg.waits;
            waits.pause(h.clock().as_ref(), |w| w.claim_look).await;
            if let Err(error) = self.take_claims(h.clone()).await {
                tracing::warn!(%error, "taking the artifact claims needs retry");
            }
        }
    }

    /// Log each claim of this host that has no build after `waits.claim_late`, once, and keep
    /// what `health` says of them. It runs beside the looks that take claims and shares no
    /// copy or lock with them, so it also tells of one that hangs.
    pub(super) async fn watch_claims(&self, h: &Bus) {
        if h.host().is_none() {
            return std::future::pending().await;
        }
        let mut ages = ClaimAges::default();
        loop {
            for id in self.see_claims(h.as_ref(), &mut ages).await {
                tracing::warn!(%id, "a landed artifact for this host has no build after \
                    builder.waits.claim_late");
            }
            let waits = &self.lane.cfg.waits;
            waits.pause(h.clock().as_ref(), |w| w.claim_look).await;
        }
    }

    /// One look of [`Self::watch_claims`]: the claims that are late and not told yet. A
    /// hub that does not answer is waited for no longer than until the next look is due.
    pub(super) async fn see_claims(&self, h: &dyn Hub, ages: &mut ClaimAges) -> Vec<String> {
        use hgl_ai_kit::Check;
        let waits = &self.lane.cfg.waits;
        let clock = h.clock();
        let read = tokio::select! {
            read = self.waiting_claims(h, ages) => read,
            () = waits.pause(clock.as_ref(), |w| w.claim_look) => {
                Err(anyhow::anyhow!("the hub did not answer within builder.waits.claim_look"))
            }
        };
        let (check, new) = match read {
            Err(error) => {
                let why = format!("not known: {error}");
                let check = Check::warn(CLAIMS_CHECK, why, "check that the hub runs");
                (check, Vec::new())
            }
            Ok((waiting, late)) => {
                let check = match late.first() {
                    None => Check::ok(CLAIMS_CHECK, format!("{waiting} not started, none late")),
                    Some(first) => Check::warn(
                        CLAIMS_CHECK,
                        format!(
                            "{} of {waiting} landed artifacts for this host have no build after \
                             {}s (builder.waits.claim_late), first {first}",
                            late.len(),
                            waits.get().claim_late.as_secs()
                        ),
                        "see `hgl-ai build status ID`: a release waits for its packages; else \
                         read the builder's log",
                    ),
                };
                ages.told.retain(|id| late.contains(id));
                let new = late.into_iter().filter(|id| ages.told.insert(id.clone()));
                (check, new.collect())
            }
        };
        self.claims_seen.send_replace(Some(check));
        new
    }

    /// How many claims of this host have no build, and which of them wait for it longer than
    /// `waits.claim_late`, by the hub's times: a claim that is made or moved now is not late,
    /// however old its landing is.
    async fn waiting_claims(
        &self,
        h: &dyn Hub,
        ages: &mut ClaimAges,
    ) -> Result<(usize, Vec<String>)> {
        let here = &self.lane.cfg.host;
        let claims = newest(&mut ages.claims, h, CLAIMS).await?;
        // Second, so that a claim that was just taken has its record here. Read at each look:
        // a record can go again.
        let builds = newest(&mut ages.builds, h, PREFIX).await?;
        let mut waiting = Vec::new();
        for (name, claim) in claims.iter() {
            if let Some(id) = name.strip_prefix(CLAIMS)
                && claim.value["host"] == *here
                && !builds
                    .get(&key(id))
                    .is_some_and(|build| is_build_of(&build.value, &claim.value))
            {
                waiting.push((id.to_owned(), assigned(claim)));
            }
        }
        let count = waiting.len();
        if count > 0 {
            let now = alive::hub_now(h, here).await?;
            let limit = self.lane.cfg.waits.get().claim_late;
            waiting.retain(|(_, since)| (now - *since).to_std().is_ok_and(|age| age > limit));
        }
        Ok((count, waiting.into_iter().map(|(id, _)| id).collect()))
    }

    /// What the last look of [`Self::watch_claims`] found. It asks nothing of the hub.
    pub(super) fn claims_check(&self) -> hgl_ai_kit::Check {
        let seen = self.claims_seen.borrow().clone();
        seen.unwrap_or_else(|| hgl_ai_kit::Check::ok(CLAIMS_CHECK, "not looked at yet"))
    }

    /// The build of a newer landing that takes the place of `r`, if only a landing asked for
    /// `r`. One that runs goes on while other work waits for it.
    pub(super) async fn replaced_landing(&self, h: &dyn Hub, r: &Value) -> Result<Option<String>> {
        let Some(by) = self.newer_landing(h, r).await? else {
            return Ok(None);
        };
        let stays = r["status"] != "queued" && self.is_awaited(h, r).await?;
        Ok((!stays).then_some(by))
    }

    async fn newer_landing(&self, h: &dyn Hub, r: &Value) -> Result<Option<String>> {
        if !only_landed(r) {
            return Ok(None);
        }
        let claims = match h.host() {
            Some(_) => Some(self.claims(h).await?),
            None => None,
        };
        // Read projections second. A claim retains its queued submission
        // forever, even after the projected build was cancelled or moved.
        let history = self.history(h).await?;
        let unprojected = claims
            .iter()
            .flat_map(|docs| docs.iter())
            .filter_map(|(name, doc)| {
                let id = name.strip_prefix(CLAIMS)?;
                let row = &doc.value["submission"];
                (row["status"] == "queued" && row["id"] == id && !history.contains_key(&key(id)))
                    .then_some(row)
            });
        let rows = history.values().map(|doc| &doc.value);
        Ok(newer(r, rows.chain(unprojected)).map(str::to_owned))
    }

    /// Whether another build follows the running build `r` for the same work, or a release
    /// that has not chosen its packages yet may need the one that `r` makes.
    async fn is_awaited(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let claims = match h.host() {
            Some(_) => Some(self.claims(h).await?),
            None => None,
        };
        // Second, so that a claim that was just taken has its record here.
        let history = self.history(h).await?;
        let rows = || history.values().map(|doc| &doc.value);
        let mut waiting = rows().filter(|v| pending(v) && v["id"] != r["id"]);
        if r["fingerprint"].is_string() && waiting.any(|v| v["fingerprint"] == r["fingerprint"]) {
            return Ok(true);
        }
        // Each release, and what it was asked for with.
        let recorded = rows()
            .filter(|v| {
                v["unit"] == "release"
                    && pending(v)
                    && v["packed"].is_null()
                    && newer(v, rows()).is_none()
            })
            .map(|v| (v, asked_body(&v["asked"])));
        let claimed = claims
            .iter()
            .flat_map(|docs| docs.iter())
            .filter_map(|(name, doc)| {
                let id = name.strip_prefix(CLAIMS)?;
                let body = asked_body(&doc.value["asked"]);
                (body["unit"] == "release" && !history.contains_key(&key(id)))
                    .then_some((body, body))
            });
        let platform = format!("{}-{}", field(r, "platform")?, field(r, "arch")?);
        for (release, body) in recorded.chain(claimed) {
            if ["repo", "platform", "arch"]
                .iter()
                .any(|k| release[*k] != r[*k])
            {
                continue;
            }
            let packages = match self.placement_data(h, body).await {
                Ok(data) => data.packages,
                Err(error) if is_away(&error) => return Err(error),
                // Nothing tells what it packs, so it may need this one.
                Err(_) => Value::Null,
            };
            if self.can_supply(h, release, &packages, &platform, r).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Each host announces its start before reading the others. Revisions in
    /// the builder bucket increase across keys. Of simultaneous contenders
    /// only the first can see no earlier announcement. A running build keeps
    /// the turn even when progress writes have raised its revision.
    pub(super) async fn unit_turn(&self, h: &dyn Hub, d: &Doc) -> Result<UnitTurn> {
        let r = &d.value;
        if let Some(id) = self.newer_landing(h, r).await? {
            return Ok(UnitTurn::Superseded(id));
        }
        let history = self.history(h).await?;
        for other in history.values() {
            let v = &other.value;
            if v["host"] != r["host"]
                && v["id"] != r["id"]
                && crate::lane::pooled(v)
                && same_target(r, v)
                && starting_or_running(v)
                && (v["status"] == "running" || other.revision < d.revision)
            {
                return Ok(UnitTurn::Wait(field(v, "id")?.into()));
            }
        }
        Ok(UnitTurn::Start)
    }

    // A queued build or a claim has no checkout version yet. Its head
    // may still identify that version through a snapshot or Git history.
    async fn can_supply(
        &self,
        h: &dyn Hub,
        body: &Value,
        packages: &Value,
        platform: &str,
        producer: &Value,
    ) -> Result<bool> {
        if producer["purpose"] != "artifact"
            || producer["unit"] == "release"
            || producer["repo"] != body["repo"]
            || producer["platform"] != body["platform"]
            || producer["arch"] != body["arch"]
            || !producer["without"].is_null()
        {
            return Ok(false);
        }
        let Some(required) = packages[platform].as_object() else {
            return Ok(true);
        };
        let unit = field(producer, "unit")?;
        let Some(version) = required.get(unit).and_then(Value::as_str) else {
            return Ok(false);
        };
        if let Some(actual) = producer["version"].as_str() {
            return Ok(actual == version);
        }
        let Some(head) = producer["head"].as_str() else {
            return Ok(true);
        };
        if producer["head"] == body["head"] {
            return Ok(true);
        }
        // Missing comparison data is not proof of a different version.
        let actual = self.version_of(h, producer, head, platform).await?;
        Ok(actual.is_none_or(|actual| actual == version))
    }

    /// The version that `producer`, which has none yet, builds at `head`, where a
    /// snapshot or the Git history tells it.
    async fn version_of(
        &self,
        h: &dyn Hub,
        producer: &Value,
        head: &str,
        platform: &str,
    ) -> Result<Option<String>> {
        let unit = field(producer, "unit")?;
        if let Some(index) = self.package_snapshot(h, head).await?
            && let Some(actual) = index[platform][unit].as_str()
        {
            return Ok(Some(actual.to_owned()));
        }
        let sources = &self.lane.cfg.placement_sources;
        if let Some(src) = sources.get(field(producer, "repo")?)
            && crate::recipe::unit_ok(unit)
        {
            let lane = self.lane.clone();
            let (src, dir, head) = (src.clone(), crate::unit::dir(unit), head.to_owned());
            let found = tokio::task::spawn_blocking(move || lane.version_at(&src, &dir, &head));
            return Ok(found.await?.ok());
        }
        Ok(None)
    }

    /// The pending builds of other commits that are known to make a package that
    /// `packages`, the list of the commit of `body`, requires.
    pub(super) async fn coming_packages(
        &self,
        h: &dyn Hub,
        body: &Value,
        packages: &Value,
        rows: &[&Value],
    ) -> Result<BTreeSet<String>> {
        let mut coming = BTreeSet::new();
        for r in rows {
            if !pending(r)
                || r["purpose"] != "artifact"
                || r["repo"] != body["repo"]
                || r["head"] == body["head"]
                || !r["without"].is_null()
            {
                continue;
            }
            let (Some(id), Some(unit), Some(os), Some(arch)) = (
                r["id"].as_str(),
                r["unit"].as_str(),
                r["platform"].as_str(),
                r["arch"].as_str(),
            ) else {
                continue;
            };
            let platform = format!("{os}-{arch}");
            let Some(required) = packages[&platform][unit].as_str() else {
                continue;
            };
            let version = match (r["version"].as_str(), r["head"].as_str()) {
                (Some(version), _) => Some(version.to_owned()),
                (None, Some(head)) => self.version_of(h, r, head, &platform).await?,
                (None, None) => None,
            };
            if version.as_deref() == Some(required) {
                coming.insert(id.to_owned());
            }
        }
        Ok(coming)
    }

    // Wait without holding the main tree, an execution slot or a queue
    // entry. An elected producer may not have projected its build yet.
    pub(super) async fn awaiting_packages(
        &self,
        h: &dyn Hub,
        body: &Value,
        packages: &Value,
        rows: &[&Value],
    ) -> Result<bool> {
        let platform = format!("{}-{}", field(body, "platform")?, field(body, "arch")?);
        let submitted = by_id(rows.iter().copied());
        for row in rows {
            if pending(row) && self.can_supply(h, body, packages, &platform, row).await? {
                return Ok(true);
            }
            if let Some(next) = unsubmitted(row, &submitted)
                && self.can_supply(h, body, packages, &platform, next).await?
                && !self.is_gone(h, field(next, "host")?).await?
            {
                return Ok(true);
            }
        }
        for name in h.doc_keys(CLAIMS).await? {
            if let Some(id) = name.strip_prefix(CLAIMS)
                && !submitted.contains_key(id)
                && let Some(d) = h.doc_get(&name).await?
                && self
                    .can_supply(h, body, packages, &platform, asked_body(&d.value["asked"]))
                    .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A build of this host that replaces an input of the release `r` and is pending, or
    /// saved and not submitted yet. The input itself counts for nothing any more, so the
    /// release cannot be packed yet, unless another package of the same version is here.
    pub(super) async fn replaced_input(
        &self,
        h: &dyn Hub,
        r: &Value,
    ) -> Result<Option<Replacement>> {
        let history = self.history(h).await?;
        self.replaced_among(h, r, history.values().map(|doc| &doc.value))
            .await
    }

    /// [`Self::replaced_input`] by the records `rows`.
    pub(super) async fn replaced_among<'a>(
        &self,
        h: &dyn Hub,
        r: &Value,
        rows: impl Iterator<Item = &'a Value> + Clone,
    ) -> Result<Option<Replacement>> {
        let index = by_id(rows.clone());
        let (os, arch) = (field(r, "platform")?, field(r, "arch")?);
        let platform = format!("{os}-{arch}");
        let packed = |unit: &Value, version: &Value| {
            version.is_string()
                && rows.clone().any(|v| {
                    v["unit"] == *unit
                        && v["version"] == *version
                        && package_available(rows.clone(), v, r, &self.lane.cfg.host, os, arch)
                        && self.has_package(work(v))
                })
        };
        let mut packages = None;
        for old in rows.clone() {
            if old["host"] != r["host"] {
                continue;
            }
            let mut seen = BTreeSet::new();
            let mut last = old;
            let mut saved = None;
            while let Some(from) = marked(last, &index)
                && let Some(by) = from["replaced"]["by"].as_str()
                && seen.insert(by)
            {
                if let Some(next) = unsubmitted(from, &index) {
                    saved = Some((key(field(from, "id")?), next.clone()));
                    last = next;
                    break;
                }
                let Some(&next) = index.get(by) else { break };
                last = next;
            }
            // The new build of a gate itself makes no package.
            if seen.is_empty() || !pending(last) || last["purpose"] != "artifact" {
                continue;
            }
            if packages.is_none() {
                packages = Some(
                    match self.placement_data(h, asked_body(&r["asked"])).await {
                        Ok(data) => data.packages,
                        Err(error) if is_away(&error) => return Err(error),
                        // The checkout tells what is wrong with it.
                        Err(_) => Value::Null,
                    },
                );
            }
            let packages = packages.as_ref().unwrap();
            let needed = packages[&platform]
                .get(field(old, "unit")?)
                .unwrap_or(&old["version"]);
            if self.can_supply(h, r, packages, &platform, old).await?
                && !packed(&old["unit"], needed)
            {
                let id = field(last, "id")?.to_owned();
                return Ok(Some(Replacement { id, saved }));
            }
        }
        Ok(None)
    }

    /// Wait until [`Self::replaced_input`] can have another answer than `input`.
    pub(super) async fn replacement_changed(
        &self,
        h: &dyn Hub,
        input: &Replacement,
        stop: &tokio::sync::Notify,
    ) -> Result<()> {
        // Each watch gives the current revision first, so no write is missed.
        let mut builds = h.doc_watch(&key(&input.id)).await?;
        let Some((from, next)) = &input.saved else {
            loop {
                tokio::select! {
                    () = stop.notified() => return Ok(()),
                    row = builds.next() => {
                        if !pending(&row.context("build stream ended")??.value) {
                            return Ok(());
                        }
                    }
                }
            }
        };
        let mut marks = h.doc_watch(from).await?;
        loop {
            tokio::select! {
                () = stop.notified() => return Ok(()),
                row = builds.next() => {
                    let row = row.context("build stream ended")??.value;
                    // Not where another build has the ID: the mark then gets a new one.
                    if same_build(&row, next, &self.lane.cfg.host) {
                        return Ok(());
                    }
                }
                row = marks.next() => {
                    let row = row.context("build stream ended")??.value;
                    if row["replaced"]["by"] != input.id.as_str() {
                        return Ok(());
                    }
                }
            }
        }
    }

    pub(super) async fn place_artifact(
        &self,
        h: Bus,
        id: &str,
        issue: u64,
        asked: Value,
        landed: &Message,
    ) -> Result<()> {
        let name = claim_doc(id);
        if h.doc_get(&name).await?.is_none() {
            let selected = if let Some(old) = h.doc_get(&key(id)).await? {
                // The caller goes on to the next ID, at each delivery the same one.
                ensure!(old.value["asked"] == asked, IdTaken);
                ensure!(old.value["landing"] == issue, "artifact of another landing");
                Some(field(&old.value, "host")?.to_owned())
            } else {
                self.select(h.as_ref(), asked_body(&asked), None, None)
                    .await?
            };
            let here = &self.lane.cfg.host;
            let owner = selected.as_ref().unwrap_or(here);
            let candidate = json!({"host":owner,
                "unsupported":selected.is_none(), "asked":asked, "landing":issue, "landing_seq":landed.place.seq,
                "asked_at":landed.accepted_at().unwrap_or_else(|| h.clock().now())});
            match h.doc_create(&name, candidate).await {
                // Its owner may not have come to this landing yet.
                Ok(_) if owner != here => {
                    if let Err(error) = owner::replace(h.as_ref(), WAKE, json!({})).await {
                        tracing::warn!(%name, %error, "claim wake failed, its owner looks again");
                    }
                }
                Ok(_) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.submit_owned(h, &name, &asked, issue).await
    }

    /// The record of the build `id` for its `claim`, whose owner may come to it much later
    /// than the landing.
    pub(super) fn of_claim(&self, h: &dyn Hub, id: &str, claim: &Value) -> Value {
        let mut r = self.initial(h, id, claim["asked"].clone());
        for k in ["landing", "landing_seq"] {
            if let Some(v) = claim.get(k) {
                r[k] = v.clone();
            }
        }
        // A claim from before `asked_at` has none.
        if let Ok(at) = serde_json::from_value(claim["asked_at"].clone()) {
            rank::ask_at(&mut r, at);
        }
        r
    }

    // Commit the entire queue entry (or terminal result) on the same
    // revision as the election. The build key is an idempotent projection
    // of that decision, including after a crash between the two writes.
    pub(super) async fn submit_owned(
        &self,
        h: Bus,
        name: &str,
        asked: &Value,
        issue: u64,
    ) -> Result<()> {
        let body = asked_body(asked);
        let id = field(body, "id")?;
        let here = &self.lane.cfg.host;
        loop {
            let mut claim = h.doc_get(name).await?.context("lost artifact claim")?;
            ensure!(
                claim.value["asked"] == *asked && claim.value["landing"] == issue,
                "artifact id collision"
            );
            // The ID may have been kept for another build before this claim was there. Nobody
            // has begun this one then: each looks here first.
            let row = json!({"id":id,"asked":asked});
            let record = h.doc_get(&key(id)).await?;
            let other = record.is_some_and(|d| d.value["asked"] != *asked);
            if other || !ids::keeps(h.as_ref(), &row).await? {
                ids::withdraw(h.as_ref(), &row).await?;
                match h.doc_delete(name, claim.revision).await {
                    Ok(()) => return Err(IdTaken.into()),
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            let owner = field(&claim.value, "host")?;
            ensure!(
                valid_submission(&claim.value, id),
                "invalid artifact submission"
            );
            if let Some(d) = h.doc_get(&key(id)).await? {
                if d.value["asked"] != *asked {
                    continue;
                }
                ensure!(d.value["landing"] == issue, "artifact of another landing");
                if d.value["host"] != claim.value["host"]
                    && h.doc_get(name)
                        .await?
                        .is_some_and(|current| current.revision != claim.revision)
                {
                    continue;
                }
                // The claim keeps the builder that submitted it. Its build can move later.
                ensure!(
                    d.value["host"] == claim.value["host"] || had(&d.value, owner),
                    "wrong artifact owner"
                );
                if d.value["host"] == *here && d.value["status"] == "queued" {
                    // The create may have succeeded just before a lost reply.
                    self.start_claimed(h, &d.value, name).await?;
                } else if unplaced(&d.value) && d.value["published"] != true {
                    // Whoever finds it finishes it: its reporter may be gone.
                    publish(h.as_ref(), &d.value, &self.lane).await?;
                    self.artifact_ended(h.as_ref(), id).await?;
                }
                return Ok(());
            }
            if let Some(submission) = claim.value.get("submission") {
                // Queued work is its owner's. An end without any builder is not work.
                if owner != here && !unplaced(submission) {
                    return Ok(());
                }
                match h.doc_create(&key(id), submission.clone()).await {
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => {
                        self.retry_claim(name);
                        return Err(e.into());
                    }
                    Ok(_) if unplaced(submission) => {
                        publish(h.as_ref(), submission, &self.lane).await?;
                        self.artifact_ended(h.as_ref(), id).await?;
                    }
                    Ok(_) => self.start_claimed(h, submission, name).await?,
                }
                return Ok(());
            }
            // A peer may have elected us from stale directory reports.
            // Recheck even if a concurrent worker already repaired them.
            if owner == here {
                self.refresh_inputs(h.as_ref(), body).await?;
            }
            let unplaced = claim.value["unsupported"] == true;
            if owner == here
                || unplaced
                || self
                    .select(h.as_ref(), body, None, Some(owner))
                    .await?
                    .is_none()
            {
                let placement = self
                    .recheck_claim(h.as_ref(), body, (!unplaced).then_some(owner))
                    .await?;
                if matches!(placement, routing::Placement::AwaitingPackages(_)) {
                    self.retry_claim(name);
                    return Ok(());
                }
                // Settle it in one write. A builder that comes back finds the
                // claim taken, and only `again` places the build anew.
                if let routing::Placement::Away(builder, reason) = &placement {
                    let mut r = self.of_claim(h.as_ref(), id, &claim.value);
                    routing::away(h.as_ref(), &mut r, builder, reason);
                    assign(&mut claim, here);
                    claim.value["unsupported"] = true.into();
                    claim.value["submission"] = r;
                    match h.doc_update(name, claim.value, claim.revision).await {
                        Ok(_) | Err(HubError::Conflict { .. }) => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
                let selected = placement.host();
                let next = selected.as_ref().unwrap_or(here);
                if next != owner || claim.value["unsupported"] != selected.is_none() {
                    assign(&mut claim, next);
                    claim.value["unsupported"] = selected.is_none().into();
                    match h.doc_update(name, claim.value, claim.revision).await {
                        Ok(_) => owner::replace(h.as_ref(), WAKE, json!({})).await?,
                        Err(HubError::Conflict { .. }) => continue,
                        Err(e) => return Err(e.into()),
                    };
                    continue;
                }
            }

            // Reselection may have found the same peer eligible again.
            if owner != here {
                self.retry_claim(name);
                return Ok(());
            }
            let mut r = self.of_claim(h.as_ref(), id, &claim.value);
            let unavailable = claim.value["unsupported"] == true;
            if unavailable {
                self.end_unsupported(h.as_ref(), &mut r).await?;
            }
            assign(&mut claim, here);
            claim.value["submission"] = r;
            match h.doc_update(name, claim.value, claim.revision).await {
                Ok(_) | Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Queue the build `r` of the claim `name`, and end the older ones that it replaces.
    async fn start_claimed(&self, h: Bus, r: &Value, name: &str) -> Result<()> {
        let started = self.start_queued(h.clone(), field(r, "id")?).await;
        self.end_older(h.as_ref(), r).await;
        if started.is_err() {
            self.retry_claim(name);
        }
        started
    }

    fn retry_claim(&self, name: &str) {
        self.unsubmitted.lock().unwrap().insert(name.into());
        self.retry_landing.notify_one();
    }

    pub(super) async fn resume_artifacts(&self, h: Bus, startup: bool) -> Result<()> {
        let names: Vec<_> = if startup {
            let claims = self.claims(h.as_ref()).await?;
            let builds = self.history(h.as_ref()).await?;
            claims
                .iter()
                .filter(|(name, claim)| !settled_claim(name, &claim.value, &builds))
                .map(|(name, _)| name.clone())
                .collect()
        } else {
            std::mem::take(&mut *self.unsubmitted.lock().unwrap())
                .into_iter()
                .collect()
        };
        for name in names {
            let result = async {
                // It went back, as its ID is another build's. The landing makes a new one.
                let Some(d) = h.doc_get(&name).await? else {
                    return Ok(());
                };
                let issue = d.value["landing"].as_u64().context("missing landing")?;
                self.submit_owned(h.clone(), &name, &d.value["asked"], issue)
                    .await
            }
            .await;
            if let Err(error) = result
                && !error.is::<IdTaken>()
            {
                tracing::warn!(%name,%error,"artifact submission needs retry");
                self.retry_claim(&name);
            }
        }
        Ok(())
    }

    pub(super) async fn record_landing(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        part: Value,
    ) -> Result<()> {
        let _lock = self.cleanup.lock().await;
        let name = self.save_landing(h, repo, issue, part).await?;
        self.attempt_remove(h, &name).await;
        Ok(())
    }

    /// The key only wakes the owner. A restart recovers the work from the row.
    pub(super) async fn queue_landing(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        part: Value,
    ) -> Result<()> {
        let name = self.save_landing(h, repo, issue, part).await?;
        if self.saved_landings.lock().unwrap().insert(name) {
            self.landing_saved.notify_one();
        }
        Ok(())
    }

    pub(super) async fn remove_saved(&self, h: &dyn Hub) {
        let names = std::mem::take(&mut *self.saved_landings.lock().unwrap());
        for name in names {
            let _lock = self.cleanup.lock().await;
            self.attempt_remove(h, &name).await;
        }
    }

    /// Delivery can add a half while tree works. Join at the revision read so
    /// neither this write nor the remover's final update can lose a newer end.
    async fn save_landing(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        part: Value,
    ) -> Result<String> {
        let name = landing(h, repo, issue);
        loop {
            let mut old = h.doc_get(&name).await?;
            if let Some(row) = &mut old {
                keep_date(row);
            }
            let row = old
                .as_ref()
                .map(|r| r.value.clone())
                .unwrap_or_else(|| json!({"repo":repo,"issue":issue}));
            let Some(row) = joined(row, &part)? else {
                // The answer to the write can have been lost, with the cleanup still to do.
                return Ok(name);
            };
            let wrote = match old {
                Some(d) => h.doc_update(&name, row, d.revision).await,
                None => h.doc_create(&name, row).await,
            };
            match wrote {
                Ok(_) => {
                    if part["left"].is_string() {
                        self.left_changed();
                    }
                    return Ok(name);
                }
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Whether `builds` are the artifacts of the landing at the place `seq`: each has its event
    /// on record, or it has none to build. The claim tells it for one that no builder has
    /// submitted yet.
    async fn are_of_landing(&self, h: &dyn Hub, builds: &[Value], seq: u64) -> Result<bool> {
        let place = hgl_ai_kit::Place::new(hgl_ai_kit::hub::EVENTS, seq);
        let Some(event) = h.read_at(&place).await? else {
            return Ok(false);
        };
        if event.env.kind != "evt.lander.landed" || builds.is_empty() {
            return Ok(event.env.kind == "evt.lander.landed" && no_artifacts(&event.body));
        }
        for id in builds {
            let id = id.as_str().context("bad artifact id")?;
            let asked = match h.doc_get(&key(id)).await? {
                Some(build) => Some(build),
                None => h.doc_get(&claim_doc(id)).await?,
            };
            if !asked.is_some_and(|d| d.value["asked"]["event"]["id"] == event.env.id.as_str()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The builds of the landing `l` that the cleanup by `row` waits for, and the number that
    /// they have as their landing. `None`: not known yet. A landing that names only its PR is
    /// kept under that number, whichever issue the coordinator finds it to be of. An earlier
    /// builder kept the builds without the place of their landing.
    async fn landing_builds(
        &self,
        h: &dyn Hub,
        row: &Value,
        l: &Value,
    ) -> Result<Option<(u64, Vec<Value>)>> {
        let (repo, issue) = (field(row, "repo")?, row["issue"].as_u64());
        let issue = issue.context("missing issue")?;
        let number = l["landed_as"].as_u64().unwrap_or(issue);
        if let Some(builds) = l["builds"].as_array() {
            return Ok(Some((number, builds.clone())));
        }
        let kept = match number == issue {
            true => None,
            false => h.doc_get(&landing(h, repo, number)).await?,
        };
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let mut unplaced = Vec::new();
        if let Some(kept) = kept {
            for half in list(&kept.value["landings"]) {
                if half["seq"] == l["seq"] && half["evt"] == l["evt"] {
                    return Ok(Some((number, list(&half["builds"]))));
                }
            }
            if kept.value["ended"].is_null() && kept.value["builds"].is_array() {
                unplaced.push(list(&kept.value["builds"]));
            }
        } else if number == issue {
            let mut earlier = list(&row["earlier"]);
            earlier.retain(|half| half["seq"].is_null() && half["builds"].is_array());
            unplaced.extend(earlier.iter().map(|half| list(&half["builds"])));
        }
        let Some(seq) = l["seq"].as_u64() else {
            return Ok(None);
        };
        for builds in unplaced {
            if self.are_of_landing(h, &builds, seq).await? {
                return Ok(Some((number, builds)));
            }
        }
        Ok(None)
    }

    /// Put the builds of each landing that `row` waits for in it, where they are known by now.
    /// True: it is to be written. What tells whose builds they are can be gone at a later look.
    async fn know_builds(&self, h: &dyn Hub, row: &mut Value) -> Result<bool> {
        let mut found = Vec::new();
        let mut knew = false;
        if row["builds"].is_null()
            && let Some((_, builds)) = self.landing_builds(h, row, &own_landing(row)).await?
        {
            found.push(json!(builds));
            row["builds"] = json!(builds);
            knew = true;
        }
        let mut earlier = row["earlier"].as_array().cloned().unwrap_or_default();
        for l in &mut earlier {
            if l["builds"].is_null()
                && let Some((_, builds)) = self.landing_builds(h, row, l).await?
            {
                found.push(json!(builds));
                l["builds"] = json!(builds);
                knew = true;
            }
        }
        if knew {
            // They have their place now.
            earlier.retain(|l| !l["seq"].is_null() || !found.contains(&l["builds"]));
            row["earlier"] = earlier.into();
        }
        Ok(knew)
    }

    /// The half of a task's row that the handled landing `m` gives, with its artifact `builds`.
    /// `None`: it is of an earlier EVT, in which no end is proven any more.
    pub(super) async fn landing_part(
        &self,
        h: &dyn Hub,
        m: &Message,
        builds: Vec<String>,
    ) -> Result<Option<Value>> {
        let evt = evt_made(h).await?;
        let today = m.accepted_at().is_none_or(|at| at >= evt);
        let part = json!({"builds":builds,"landed_seq":m.place.seq,"landed_evt":evt});
        Ok(today.then_some(part))
    }

    /// The decision's half and, for recovery only, the landing half we can
    /// reconstruct when the verified trigger explicitly requires no builds.
    pub(super) async fn end_part(
        &self,
        h: &dyn Hub,
        m: &Message,
        repo: &str,
        issue: u64,
    ) -> Result<(Value, Option<(u64, Value)>)> {
        let row = h.doc_get(&landing(h, repo, issue)).await?;
        let history = self.history(h).await?;
        let docs = docs_of(&history, repo, issue);
        let pulls = docs
            .iter()
            .filter_map(|doc| doc.value["asked"]["request"]["env"]["about"]["pr"].as_u64())
            .collect();
        let closed = m.body["action"] == "closed";
        let mut end = ending(h, m, (repo, issue), &pulls).await?;
        if closed
            && m.body.get("trigger_evt_created").is_none()
            && let Ok(told) = &end
            && !is_of_today(row.as_ref(), &told.end, m.place.seq)
        {
            end = Err("nothing proves of which EVT the closure is that the decision names");
        }
        Ok(match end {
            Ok(Verified { end, number, empty }) => {
                let mut part = end.part(&m.env.id);
                part["ended_told"] = m.place.seq.into();
                if closed {
                    part["builds"] = json!([]);
                } else if number != Some(issue) {
                    part["landed_as"] = json!(number);
                }
                let landing = number.filter(|_| !closed && empty).map(|number| {
                    (
                        number,
                        json!({"builds":[],"landed_seq":end.seq,"landed_evt":end.evt}),
                    )
                });
                (part, landing)
            }
            Err(why) => {
                let place = format!("{}={repo}={issue}", self.lane.cfg.host);
                warn_left(&place, why);
                (json!({"left":why,"left_by":m.env.id}), None)
            }
        })
    }

    /// Whether the task of the build `r` has ended, so that this builder's own cleanup would
    /// have ended the build. A landed artifact outlasts its task. One that was asked for
    /// before the end is over, in whichever EVT. A later ask is of the life that it names,
    /// which is the place in EVT at which the task was opened again: it is over if that is
    /// before the end, which only places of one EVT can tell.
    pub(super) async fn task_over(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let Some(issue) = task_issue(r).filter(|_| r["landing"].is_null()) else {
            return Ok(false);
        };
        let row = h.doc_get(&landing(h, field(r, "repo")?, issue)).await?;
        let Some(row) = row.filter(|row| row.value["ended"] == true) else {
            return Ok(false);
        };
        let of_end = |seq| life(r).is_none_or(|life| life < seq);
        let Some(end) = Ending::of(&row.value) else {
            // The row of an earlier builder proves no place to be the one that ended. It still
            // keeps the work of that life from starting again. An EVT that was made since has
            // places of its own.
            if admitted(r).is_some_and(|(evt, _)| evt > ended_before(&row)) {
                return Ok(false);
            }
            return Ok(of_end(row.value["ended_seq"].as_u64().unwrap_or(0)));
        };
        match end.ends_stamped(r) {
            Some(true) => return Ok(true),
            // Without an explicit life the admission stamp alone dates the request.
            Some(false) if life(r).is_none() => return Ok(false),
            _ => {}
        }
        Ok(of_end(end.seq) && evt_made(h).await? == end.evt)
    }

    /// Resume the saved landings. A listing that fails is tried again, also at the start.
    pub(super) async fn look_at_landings(&self, h: &dyn Hub) {
        if let Err(error) = self.resume_landings(h).await {
            tracing::warn!(%error, "listing the landings needs retry");
            self.retry_landing.notify_one();
        }
    }

    /// A build home can have an opening but no delivery of its end. Search from the
    /// oldest such opening to a fixed tail, once for all tasks. Limit each look so
    /// long histories yield to the owner's other work. Restarts can repeat the scan.
    pub(super) async fn discover_ends(&self, h: &dyn Hub) -> Result<()> {
        use hgl_ai_kit::{EventStep, Place};

        let mut cursor = self.end_scan.lock().await;
        let evt = h.stream_state(EVT).await?;
        let history = self.history(h).await?;
        let prefix = prefix(h);
        let retirements = self
            .retirements
            .get_or_try_init(|| h.doc_hold(&prefix))
            .await?
            .newest()
            .await?;
        let host = self.lane.cfg.host.as_str();
        let mut tasks = BTreeMap::new();
        let mut openings = BTreeSet::new();
        let previous = cursor.as_ref().filter(|scan| scan.evt == evt.created);
        let mut after = previous.map_or(evt.last, |scan| scan.through);
        for doc in history.values() {
            let r = &doc.value;
            let opening = &r["openings"][host];
            if r["gone"] == true && r["host"] == host {
                continue;
            }
            let Some(id) = opening["id"].as_str() else {
                continue;
            };
            let (Some(repo), Some(issue)) = (r["repo"].as_str(), task_issue(r)) else {
                continue;
            };
            let Some(seen) = opening_seen(opening, evt.created) else {
                continue;
            };
            if retirements
                .get(&landing(h, repo, issue))
                .is_some_and(|row| {
                    settled(&row.value)
                        && Ending::of(&row.value).is_some_and(|end| end.follows(opening))
                })
            {
                continue;
            }
            let key = (repo.to_owned(), issue, id.to_owned(), seen);
            if previous.is_none_or(|scan| !scan.openings.contains(&key)) {
                after = after.min(seen);
            }
            openings.insert(key);
            let first = tasks.entry((repo, issue)).or_insert(seen);
            *first = (*first).min(seen);
        }
        let Some(first) = tasks.values().copied().min() else {
            *cursor = None;
            return Ok(());
        };
        after = after.max(first);
        let tail = Place::new(&evt.stream, evt.last);
        let filters = [EVT.to_owned()];
        for _ in 0..512 {
            if after >= tail.seq {
                break;
            }
            let at = Place::new(&evt.stream, after);
            let step = h.event_next(&filters, &at, &tail).await?;
            let Some(place) = step.place() else {
                break;
            };
            after = place.seq;
            let EventStep::Event(m) = step else {
                continue;
            };
            if !is_end_decision(&m) {
                continue;
            }
            let Some(task) = &m.env.about else {
                continue;
            };
            let (Some(repo), Some(issue)) = (task.repo.as_deref(), task.issue) else {
                continue;
            };
            let Some(&seen) = tasks.get(&(repo, issue)) else {
                continue;
            };
            if m.body["trigger"].as_u64().is_none_or(|seq| seq <= seen) {
                continue;
            }
            let (part, landing) = self.end_part(h, &m, repo, issue).await?;
            if let Some((number, half)) = landing {
                self.record_landing(h, repo, number, half).await?;
            }
            self.record_landing(h, repo, issue, part).await?;
        }
        *cursor = Some(EndScan {
            evt: evt.created,
            through: after,
            openings,
        });
        if after < tail.seq {
            self.retry_landing.notify_one();
        }
        Ok(())
    }

    pub(super) async fn resume_landings(&self, h: &dyn Hub) -> Result<()> {
        let prefix = prefix(h);
        let held = self
            .retirements
            .get_or_try_init(|| h.doc_hold(&prefix))
            .await?;
        let rows = held.newest().await?;
        // A lost final write reply can leave a checkout blocked even when
        // the refreshed copy already says done. Recheck those keys too.
        let mut pending: BTreeSet<_> = self
            .slots
            .pending_removals()
            .into_iter()
            .map(|(repo, issue)| landing(h, &repo, issue))
            .collect();
        for (name, row) in rows.iter() {
            if row.value["ended"] == true && !settled(&row.value) {
                pending.insert(name.clone());
            }
        }
        drop(rows);
        for name in pending {
            let _lock = self.cleanup.lock().await;
            self.attempt_remove(h, &name).await;
        }
        self.discover_ends(h).await
    }
    pub(super) async fn artifact_ended(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let build = get(h, id).await?;
        if let Some(issue) = build.value["landing"].as_u64() {
            let repo = field(&build.value, "repo")?;
            if h.host().is_some()
                && let Err(error) =
                    owner::replace(h, WAKE, json!({"repo":repo, "issue":issue})).await
            {
                tracing::warn!(%error, "completion wake failed, pending joins will retry");
            }
            let _lock = self.cleanup.lock().await;
            // The next builder looks at the landing once it finds the build let go.
            if !self.handed_over() {
                self.attempt_remove(h, &landing(h, repo, issue)).await;
            }
        }
        Ok(())
    }

    /// Not before the first list of the checkouts: tree could hold up the start, or a request
    /// behind this event. The owner task then looks at all landings before a build starts.
    async fn attempt_remove(&self, h: &dyn Hub, name: &str) {
        if self.slots.awaits_list() {
            return;
        }
        // Callers hold cleanup. Even the first read can fail, so use the key to identify
        // the checkout. Keep it out of the queue until no automatic removal is owed.
        let result = self.try_remove(h, name).await;
        let task = name
            .strip_prefix(&prefix(h))
            .and_then(|s| s.rsplit_once('.'));
        if let Some((repo, number)) = task
            && let Ok(issue) = number.parse()
        {
            let pending = !matches!(result, Ok(Cleanup::Settled));
            self.slots.retiring(repo, issue, pending);
        }
        if let Err(error) = result {
            tracing::warn!(%name,%error,"task cleanup needs retry");
            self.retry_landing.notify_one();
        }
    }

    pub(super) async fn salvage_target(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
    ) -> Result<Value> {
        let row = h.doc_get(&landing(h, repo, issue)).await?;
        Ok(row.map_or(Value::Null, |d| salvage_of(&d.value)))
    }

    // The override holds cleanup and tree has already removed this place.
    // Journal that fact before deleting files so recovery needs no second removal.
    // The row's own end still says which builds this covers, however late a retry is.
    pub(super) async fn finish_salvage(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        target: &Value,
        request: &str,
    ) -> Result<bool> {
        if target.is_null() {
            return Ok(false);
        }
        let name = landing(h, repo, issue);
        let known = loop {
            let Some(mut row) = h.doc_get(&name).await? else {
                return Ok(true);
            };
            if row.value["salvaged_by"] == request {
                // This request wrote the journal but may not have updated
                // even the first build from its snapshot.
                break target["known"] == true;
            }
            if salvage_of(&row.value) != *target {
                // Never attribute an old removal to a different end or its builds.
                return Ok(true);
            }
            keep_date(&mut row);
            let known = target["known"] == true;
            let fields = row.value.as_object_mut().context("bad landing record")?;
            for key in ["left", "left_by", "waiting_for_salvage"] {
                fields.remove(key);
            }
            fields.insert("salvaged".into(), true.into());
            fields.insert("salvaged_by".into(), request.into());
            if !known {
                fields.insert("done".into(), true.into());
            }
            match h.doc_update(&name, row.value, row.revision).await {
                Ok(_) => break known,
                Err(HubError::Conflict { .. }) => continue,
                Err(error) => return Err(error.into()),
            }
        };
        // Tree has already removed the checkout, even if clearing outputs needs a retry.
        self.slots.retiring(repo, issue, false);
        if known {
            self.try_remove(h, &name).await?;
        }
        Ok(known)
    }

    /// Leave the place of the row to the operator.
    async fn leave_place(&self, h: &dyn Hub, mut row: Doc, why: &str) -> Result<Cleanup> {
        let (repo, issue) = (field(&row.value, "repo")?, &row.value["issue"]);
        warn_left(&format!("{}={repo}={issue}", self.lane.cfg.host), why);
        row.value["left"] = why.into();
        h.doc_update(&row.name, row.value, row.revision).await?;
        self.left_changed();
        Ok(Cleanup::Settled)
    }

    // Every remover holds cleanup. A concurrent delivery can advance the row.
    async fn try_remove(&self, h: &dyn Hub, name: &str) -> Result<Cleanup> {
        let Some(mut row) = h.doc_get(name).await? else {
            return Ok(Cleanup::Settled);
        };
        if settled(&row.value) {
            return Ok(Cleanup::Settled);
        }
        keep_date(&mut row);
        if row.value["ended"] != true {
            return Ok(Cleanup::Settled);
        }
        let issue = row.value["issue"].as_u64().context("missing issue")?;
        let end = Ending::of(&row.value);
        let salvaged = row.value["salvaged"] == true;
        if self.know_builds(h, &mut row.value).await? {
            row.revision = h.doc_update(name, row.value.clone(), row.revision).await?;
        }
        let repo = field(&row.value, "repo")?;
        let mut builds = Vec::new();
        let own = own_landing(&row.value);
        let earlier = row.value["earlier"].as_array().into_iter().flatten();
        for l in std::iter::once(&own).chain(earlier) {
            let Some((number, ids)) = self.landing_builds(h, &row.value, l).await? else {
                if salvaged {
                    continue;
                }
                if end.is_none() {
                    return self.leave_place(h, row, UNDATED).await;
                }
                // Only a landing of today's EVT can still come.
                if l["evt"] != json!(evt_made(h).await?) {
                    return self.leave_place(h, row, REMADE).await;
                }
                // Nor one that EVT has no more: only its half would tell of the artifacts.
                let seq = l["seq"].as_u64().context("a landing without its place")?;
                let place = hgl_ai_kit::Place::new(hgl_ai_kit::hub::EVENTS, seq);
                if h.read_at(&place).await?.is_none() {
                    return self.leave_place(h, row, LOST).await;
                }
                return Ok(Cleanup::Waiting);
            };
            builds.extend(ids.into_iter().map(|id| (number, id)));
        }
        for (number, id) in &builds {
            let Some(build) = h
                .doc_get(&key(id.as_str().context("bad artifact id")?))
                .await?
            else {
                self.retry_landing.notify_one();
                return Ok(Cleanup::Waiting);
            };
            if h.host().is_some() {
                let claim = h
                    .doc_get(&format!("{CLAIMS}{}", field(&build.value, "id")?))
                    .await?
                    .context("lost artifact claim")?;
                ensure!(
                    claim.value["asked"] == build.value["asked"]
                        && claim.value["landing"] == *number
                        && build.value["landing"] == *number,
                    "wrong landing artifact"
                );
            }
            // It ended while its builders were away, or its builder is gone since. Once all
            // that could still run it are retired, no retry can use the place.
            let r = &build.value;
            if r["status"] == "not-run" && r["superseded_by"].is_string() {
                continue;
            }
            let left = r["away"].is_string()
                || r["status"] == "not-run" && self.is_gone(h, field(r, "host")?).await?;
            let over = left && !self.can_retry(h, r).await?;
            if !judged(&build.value)
                && build.value["not_run_cause"] != "no-builder"
                && !over
                && !self.history(h).await?.values().any(|doc| {
                    let r = &doc.value;
                    r["retry_of"] == *id && r["landing"] == build.value["landing"] && judged(r)
                })
            {
                // The result may be saved even if its wake never arrives.
                self.retry_landing.notify_one();
                return Ok(Cleanup::Waiting);
            }
        }
        if salvaged {
            // The operator had the place removed. A row of an earlier builder does not say
            // which builds were over by then, so theirs stay.
            if let Some(end) = &end {
                self.drop_task_outputs(h, repo, issue, end, &BTreeSet::new())
                    .await?;
            }
        } else {
            let Some(end) = end else {
                return self.leave_place(h, row, UNDATED).await;
            };
            // An opening holds in one EVT.
            if evt_made(h).await? != end.evt {
                return self.leave_place(h, row, REMADE).await;
            }
            let by = field(&row.value, "ended_by")?.to_owned();
            match self.remove(h, repo, issue, &end, by).await {
                Ok(None) => {}
                Ok(Some(why)) => return self.leave_place(h, row, why).await,
                Err(e) if e.is::<crate::lane::NotOnForge>() => {
                    let place = format!("{}={repo}={issue}", self.lane.cfg.host);
                    tracing::warn!(%name, %e, "task cleanup waits for \
                        `hgl-ai build override tree-remove {place} --reason TEXT`, which saves the work");
                    row.value["waiting_for_salvage"] = true.into();
                    h.doc_update(name, row.value, row.revision).await?;
                    self.left_changed();
                    return Ok(Cleanup::Settled);
                }
                Err(e) => return Err(e),
            }
        }
        row.value["done"] = true.into();
        h.doc_update(name, row.value, row.revision).await?;
        Ok(Cleanup::Settled)
    }
}

fn valid_submission(claim: &Value, id: &str) -> bool {
    let asked = &claim["asked"];
    let body = asked_body(asked);
    claim.get("submission").is_none_or(|row| {
        row["host"] == claim["host"]
            && row["asked"] == *asked
            && row["id"] == id
            && row["landing"] == claim["landing"]
            && row["purpose"] == "artifact"
            && ["repo", "unit", "head", "platform", "arch"]
                .iter()
                .all(|k| row[*k] == body[*k])
            && if claim["unsupported"] == true {
                unplaced(row)
            } else {
                row["status"] == "queued"
            }
    })
}

/// Publication follows the ID check. A matching terminal record needs no
/// dispatch or repair, even if it was moved to another host.
fn settled_claim(name: &str, claim: &Value, builds: &hgl_ai_kit::HeldDocs) -> bool {
    let Some(id) = name.strip_prefix(CLAIMS) else {
        return false;
    };
    let Some(owner) = claim["host"].as_str() else {
        return false;
    };
    let Some(doc) = builds.get(&key(id)) else {
        return false;
    };
    let row = &doc.value;
    row["published"] == true
        && matches!(row["status"].as_str(), Some("pass" | "fail" | "not-run"))
        && row["id"] == id
        && row["purpose"] == "artifact"
        && claim["landing"].is_u64()
        && asked_body(&claim["asked"])["id"] == id
        && is_build_of(row, claim)
        && (row["host"] == owner || had(row, owner))
        && valid_submission(claim, id)
}
