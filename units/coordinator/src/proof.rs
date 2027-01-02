//! Per-original bridge evidence and the round stamp from routing/stamp.rs.
//! Keep receipt history across heads, but only judge the current visit.
use crate::{
    Binding, Candidate, LandingSettings, Task, Worker,
    events::commit,
    evt::{At, Origin, in_order, ranks},
    redact::{bound, line, single_line},
    review_facts::{Carry, Change, Fact, MainFact, Proof, ProofFact, Receipt},
    review_judge::{possible, takes},
    review_policy::{Severity, repeats},
    tuning::Tuning,
    worker::valid_family as family,
};
use hgl_ai_kit::{Hub, Message, Place, Seat, Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Proofs {
    seen: BTreeMap<String, Seen>,
    requests: BTreeMap<u64, Request>,
    #[serde(default)]
    observed: BTreeMap<String, EffortHistory>,
    // Each role and binding number for which a bound event did not state the
    // effort of the bridge's document. No later event or binding ends it.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    contradicted: BTreeSet<(String, u64)>,
    conflict: bool,
    // Contradictory reviewer answers block the review stage for their PR
    // and head, on every visit, but leave an independent architect signoff
    // and other heads to be judged on their own evidence.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    review_conflicts: BTreeSet<(u64, String)>,
    // The EVT place that triggered each review or signoff request NOTE. Its
    // answer names the NOTE, so no copy of that answer can precede this place.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    request_at: BTreeMap<u64, u64>,
    // The EVT of each of these places.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    request_in: BTreeMap<u64, Origin>,
    // EVT history read for this task, as an earlier version saved it: by the
    // place each read starts after, and with no EVT.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    history: BTreeMap<u64, Read>,
    // The same, each of one EVT.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reads: Vec<Stretch>,
    // Each EVT that the task is known to have had an event in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    evts: Vec<Origin>,
    // Unproved proofs already reported.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    reported: BTreeSet<String>,
    // What architects said against a head, by the event's ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    withheld: BTreeMap<String, Withheld>,
}

/// The heads in a row that went back to their author for review findings and for
/// nothing else, oldest first, each with the findings that its note told (#9086).
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Mending {
    pr: u64,
    heads: Vec<(String, Vec<Named>)>,
    /// The first head with a Ready after them. Any later one has another reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next: Option<String>,
}

impl Mending {
    /// With this head, which went back too, after those that led to it.
    pub fn with(old: Option<Self>, pr: u64, head: &str, told: Vec<Named>) -> Self {
        let mut heads = match old {
            // The same note again, or a head that came back.
            Some(mut old) if old.pr == pr && old.has(head) => {
                let at = old.heads.iter().position(|(h, _)| h == head);
                old.heads.truncate(at.unwrap_or_default());
                old.heads
            }
            Some(old) if old.pr == pr && old.next.as_deref() == Some(head) => old.heads,
            _ => Vec::new(),
        };
        heads.push((head.to_owned(), told));
        Self {
            pr,
            heads,
            next: None,
        }
    }

    fn has(&self, head: &str) -> bool {
        self.heads.iter().any(|(h, _)| h == head)
    }

    /// Whether no head was handed in yet, so that another reason can still come.
    pub fn open(&self) -> bool {
        self.next.is_none()
    }

    /// Take the head of this Ready for the one that mends them, if none is yet. True
    /// if that is new.
    pub fn handed_in(&mut self, pr: u64, head: &str) -> bool {
        let new = self.open() && self.pr == pr && !self.has(head);
        if new {
            self.next = Some(head.to_owned());
        }
        new
    }
}

/// The role that signs a change off.
pub(crate) const ARCHITECT: &str = "architect";

/// An architect's word against a change at one head (#6103). It withdraws each
/// earlier signoff of that head, whichever seat of the role gave it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Withheld {
    seq: u64,
    /// The EVT that `seq` is of, once dispatch has read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    seat: String,
    repo: String,
    /// The head alone can name the change.
    pr: Option<u64>,
    head: String,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<String>,
}

impl Withheld {
    /// The rule of the lander's `Objection::read`: it stands whoever sent it, also
    /// from a revoked bridge. The caller has judged the sender and the body. None if
    /// it is no architect's word on a head. Without a task its pull request names it.
    pub fn read(m: &Message) -> Option<(Option<Task>, Self)> {
        let about = m.env.about.as_ref()?;
        // A refused commit is the role's word, and not the architect's.
        if m.env.role.as_deref() != Some(ARCHITECT) || m.body.get("commit_refused").is_some() {
            return None;
        }
        let seat = m.env.from_seat();
        let repo = about.repo.clone().filter(|r| hub::is_repo(r))?;
        let topic = match &seat {
            Some(Seat::Topic { issue, .. }) if about.pr.is_none() => Some(*issue),
            _ => None,
        };
        let task = about.issue.or(topic).filter(|n| *n > 0).map(|issue| Task {
            repo: repo.clone(),
            issue,
        });
        if task.is_none() && about.pr.is_none() {
            return None;
        }
        let said = Self {
            seq: m.place.seq,
            origin: None,
            seat: seat.map_or_else(|| m.env.sender.clone(), |s| s.written()),
            repo,
            pr: about.pr,
            head: about.head.clone().filter(|h| commit(h))?,
            step: about.step.clone(),
            archive: None,
            // Blanks before the text would use up its bound.
            text: line(m.body["text"].as_str().unwrap_or_default().trim_start()),
        };
        Some((task, said))
    }

    /// Save the masked objection before the task row can outlive its EVT.
    pub async fn retain(&mut self, hub: &dyn Hub, m: &Message) -> anyhow::Result<()> {
        let Some(text) = m.body["text"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
        else {
            return Ok(());
        };
        let text = crate::redact::multiline(text);
        let identity = json!([m.env.id, text]);
        let key = format!(
            "doc.coordinator.objection.{:x}",
            Sha256::digest(identity.to_string())
        );
        if hub.doc_get(&key).await?.is_none() {
            match crate::evidence::save(hub, &key, None, json!({"text": text})).await {
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.downcast_ref(),
                        Some(hgl_ai_kit::HubError::Conflict { .. })
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        self.archive = Some(key);
        Ok(())
    }

    /// Its EVT place.
    pub fn at(&self) -> At {
        At {
            seq: self.seq,
            origin: self.origin,
        }
    }

    /// Find its EVT if an earlier version saved it without. An event that names
    /// a task is the same only if that is the `owner` of this one.
    pub async fn date(
        &mut self,
        hub: &dyn Hub,
        id: &str,
        owner: Option<&Task>,
    ) -> anyhow::Result<()> {
        if self.origin.is_none() {
            let same = |m: &Message| match crate::events::fact(m) {
                Ok(crate::events::Fact::Withheld(task, said)) => {
                    task.is_none_or(|t| Some(&t) == owner) && self.says(*said)
                }
                _ => false,
            };
            let found = Origin::of_event(hub, self.seq, id, same).await?;
            self.origin = Some(found);
        }
        Ok(())
    }

    /// Whether this one says the same. The text here can be cut.
    fn says(&self, said: Self) -> bool {
        let said = said.bound(self.text.len());
        (&self.seat, &self.repo, self.pr) == (&said.seat, &said.repo, said.pr)
            && (&self.head, &self.text) == (&said.head, &said.text)
    }

    /// Keep `max_bytes` of its text.
    pub fn bound(mut self, max_bytes: usize) -> Self {
        self.text = bound(self.text, max_bytes);
        self
    }

    /// The pull request that it names.
    pub fn target(&self) -> Option<(&str, u64)> {
        Some((&self.repo, self.pr?))
    }

    pub fn seat(&self) -> &str {
        &self.seat
    }

    /// Its text as the row keeps it.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn named(&self) -> Named {
        // The same words can be against another head.
        let whole = json!([self.repo, self.pr, self.head, self.seat, self.text]);
        Named::new(self.at(), &whole)
    }

    pub fn objection(&self) -> Objection {
        Objection {
            seq: self.seq,
            named: self.named(),
            reviewer: self.seat.clone(),
            role: ARCHITECT.into(),
            model: String::new(),
            summary: self.text.clone(),
            archive: self.archive.clone(),
        }
    }
}

pub(crate) async fn objection_text(
    hub: &dyn Hub,
    key: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let Some(key) = key else { return Ok(None) };
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok(None);
    };
    let mut value: Value = crate::evidence::decode(hub, doc.value).await?;
    Ok(value["text"].take().as_str().map(str::to_owned))
}

/// Every place through this one was read, and this task's proofs folded.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Read {
    through: u64,
    // The next place holds no readable event, and never will.
    #[serde(default)]
    gap: Option<u64>,
}

/// What was read of one EVT after `from`.
#[derive(Debug, Serialize, Deserialize)]
struct Stretch {
    from: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    #[serde(flatten)]
    read: Read,
}

/// Whether both are known to be of one EVT. Two of which nothing tells are not.
fn one_evt(a: Option<Origin>, b: Option<Origin>) -> bool {
    a.zip(b).is_some_and(|(a, b)| a.same_evt(&b))
}

/// The history that a proof after its sender's cutoff still needs. An
/// earlier copy of its original would be in `(from, cutoff]`: after the
/// trigger of the request it answers, or anywhere for a proof without one.
/// If the request is of an EVT before the proof's, that is so in the one, and
/// anywhere in the other and in each that is known to have been between.
pub(crate) struct Unproved {
    pub id: String,
    pub seq: u64,
    /// The EVT to read. Nothing can be read of one that is not known.
    pub evt: Option<Origin>,
    pub from: u64,
    pub read: u64,
    pub cutoff: u64,
    pub gap: Option<u64>,
}

#[derive(Default, Debug, Serialize, Deserialize)]
struct EffortHistory {
    at: u64,
    /// The number of the binding that the event at `at` is of. None for one
    /// that ends a life, and in a row from before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    number: Option<u64>,
    /// The EVT that `at` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    available: bool,
    evidence: Option<SeatEffort>,
}

impl EffortHistory {
    fn at(&self) -> At {
        At {
            seq: self.at,
            origin: self.origin,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SeatEffort {
    binding: Binding,
    family: String,
    effort: String,
    conflict: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Request {
    head: String,
    /// The Ready that it rests on. #2946 kept the place its visit started
    /// after, which `Visit::holds` reads the same way.
    visit: u64,
    /// The EVT that `visit` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    worker: Worker,
    binding: Binding,
}

impl Request {
    fn visit(&self) -> At {
        At {
            seq: self.visit,
            origin: self.origin,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Seen {
    seq: u64,
    /// The EVT that `seq` is of, once dispatch has read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    sender: String,
    pr: u64,
    head: String,
    main: String,
    // Absent only for a targeted finding with an unverified stamp.
    reviewer: Option<Seat>,
    #[serde(default, alias = "unverified_finding")]
    original: String,
    model: String,
    family: String,
    effort: Option<String>,
    account: Option<String>,
    request: Option<u64>,
    // The request NOTE that a signoff answers. It only bounds the history to
    // read: a signoff is still keyed by its original.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signoff_request: Option<u64>,
    verdict: String,
    // The worst of its findings, if the receipt states it. A row from before this
    // field has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worst: Option<Severity>,
    evidence: String,
    base: Option<String>,
}
fn identity(m: &Message, t: &Task, signoff: bool) -> Result<Seat, &'static str> {
    let b = &m.body;
    let s = m.env.from_seat().ok_or("no stamped seat")?;
    let matches = match &s {
        Seat::Worker { role, repo, issue } => {
            !signoff
                && m.env.account.is_some()
                && m.env.model.is_some()
                && b.get("receipt_checkout").is_some()
                && repo == &t.repo
                && *issue == t.issue
                && (role == "review" || role.starts_with("review-"))
        }
        Seat::Control { .. } => signoff,
        Seat::Topic { repo, issue, .. } => signoff && repo == &t.repo && *issue == t.issue,
    };
    let role = if signoff { "architect" } else { "reviewer" };
    if !matches
        || m.env.role.as_deref() != Some(role)
        || serde_json::from_value::<Seat>(b["reviewer"].clone())
            .ok()
            .as_ref()
            != Some(&s)
    {
        return Err("reviewer disagrees with bridge");
    }
    if !b["family"].as_str().is_some_and(family)
        || !b["model"].as_str().is_some_and(|s| !s.trim().is_empty())
        || m.env
            .model
            .as_ref()
            .is_some_and(|model| b["model"] != *model)
        || b.get("receipt_identity")
            .is_some_and(|i| *i != json!([role, b["family"], b["model"]]))
        || !b["main"].as_str().is_some_and(commit)
        || !b["evidence"].as_str().is_some_and(|s| !s.trim().is_empty())
        || !matches!(b["verdict"].as_str(), Some("clean" | "findings"))
        || (signoff && (b["kind"] != "signoff" || b["verdict"] != "clean"))
        || (!signoff && b.get("kind").is_some_and(|k| k != "review"))
    {
        return Err("invalid bridge receipt");
    }
    if let Some(c) = b.get("receipt_checkout")
        && (c["main"] != b["main"]
            || !c["request"].as_u64().is_some_and(|n| n > 0)
            || !c["base"]
                .as_str()
                .is_some_and(|base| !base.is_empty() && (!hub::is_head(base) || base == b["main"])))
    {
        return Err("checkout disagrees with receipt");
    }
    Ok(match s {
        Seat::Topic { name, .. } => Seat::Control { name },
        _ => s,
    })
}

/// A finding or an objection, as a send-back or a dispute saves it. Where two EVTs
/// have gone, the place does not tell theirs apart, so its content does.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Named {
    pub at: At,
    /// Empty where an earlier version left more than one that it can be. Then it is
    /// none of them.
    #[serde(default)]
    what: String,
}

impl Named {
    fn new(at: At, whole: &Value) -> Self {
        Self {
            at,
            what: format!("{:x}", Sha256::digest(whole.to_string())),
        }
    }

    pub fn is(&self, other: &Self) -> bool {
        !self.what.is_empty() && self.what == other.what && self.at.is(&other.at)
    }
}

/// What a send-back tells its author about one review, or about an architect's
/// objection.
pub(crate) struct Objection {
    pub seq: u64,
    pub reviewer: String,
    /// The reviewer's role, which names its stage, or [`ARCHITECT`].
    pub role: String,
    /// Empty for an architect's objection, which names none.
    pub model: String,
    pub summary: String,
    pub archive: Option<String>,
    pub named: Named,
}

impl Objection {
    pub fn at(&self) -> At {
        self.named.at
    }
}

impl Seen {
    pub fn named(&self) -> Named {
        if !self.original.is_empty() {
            return Named {
                at: self.at(),
                what: self.original.clone(),
            };
        }
        // A very old row has no digest of the whole, and its evidence can be cut.
        let said = json!([self.model, self.verdict, self.evidence]);
        let whole = json!([self.reviewer, self.request, self.pr, self.head, said]);
        Named::new(self.at(), &whole)
    }

    pub fn objection(&self, model_bytes: usize) -> Objection {
        Objection {
            seq: self.seq,
            named: self.named(),
            reviewer: self
                .reviewer
                .as_ref()
                .map(Seat::written)
                .unwrap_or_default(),
            role: self.role().unwrap_or_default().to_owned(),
            model: single_line(&self.model, model_bytes),
            archive: None,
            summary: self.evidence.clone(),
        }
    }

    /// Its EVT place.
    pub fn at(&self) -> At {
        At {
            seq: self.seq,
            origin: self.origin,
        }
    }

    /// The role of the worker that gave it.
    pub fn role(&self) -> Option<&str> {
        match &self.reviewer {
            Some(Seat::Worker { role, .. }) => Some(role),
            _ => None,
        }
    }

    pub(crate) fn target(&self) -> (u64, String) {
        (self.pr, self.head.clone())
    }

    fn signoff(&self) -> bool {
        matches!(self.reviewer, Some(Seat::Control { .. }))
    }

    /// A signoff or checkout answer after its sender's revocation cutoff
    /// still folds to an earlier original at or below it, which can be
    /// delivered late.
    fn revoked_before(&self, settings: &LandingSettings) -> Option<u64> {
        (!self.original.is_empty())
            .then(|| settings.cutoff_below(&self.sender, self.seq))
            .flatten()
    }

    /// Whether the other one, as EVT holds it, says the same. A very old row has
    /// no `original`, so all that it kept has to agree.
    fn says(&self, other: &Self) -> bool {
        if !self.original.is_empty() {
            return self.original == other.original;
        }
        let mut other = other.clone();
        (other.seq, other.origin) = (self.seq, self.origin);
        other.original.clear();
        // The evidence can be cut, and the row can be older than this field.
        other.evidence = bound(other.evidence, self.evidence.len());
        other.signoff_request = self.signoff_request.and(other.signoff_request);
        other.worst = self.worst.and(other.worst);
        *self == other
    }

    fn same_original(&self, other: &Seen) -> bool {
        !self.original.is_empty() && self.original == other.original && other.at().newer(&self.at())
    }

    // The bridge resolves a tier from its host configuration. Check the
    // authenticated resolution against the seat's placement and any pins.
    fn architect(&self, rules: &crate::Rules, name: &str) -> bool {
        let Some(host) = self.sender.strip_prefix("bridge.") else {
            return false;
        };
        let mut architects = rules
            .seat
            .iter()
            .filter(|a| a.role.as_deref() == Some("architect"));
        let Some(a) = architects.next() else {
            return false;
        };
        if architects.next().is_some()
            || a.name != name
            || a.family.as_ref().is_some_and(|f| f != &self.family)
            || rules
                .models
                .get(&self.model)
                .is_some_and(|m| m.family != self.family)
            || !matches!((&a.model, &a.tier), (Some(_), None) | (None, Some(_)))
            || a.model.as_ref().is_some_and(|m| m != &self.model)
        {
            return false;
        }
        let login = if let Some(login) = &a.account {
            if !rules
                .accounts
                .get(login)
                .is_some_and(|account| account.host == host)
            {
                return false;
            }
            login
        } else {
            if a.runtime.is_none()
                || !rules
                    .fleet
                    .bridge_hosts
                    .get(host)
                    .is_some_and(|seats| seats.contains(&a.name))
            {
                return false;
            }
            a.profile.as_ref().unwrap_or(&a.name)
        };
        self.account
            .as_ref()
            .is_none_or(|provided| provided == login)
    }

    pub fn read(m: &Message, task: &Task) -> anyhow::Result<Self> {
        use anyhow::{Context, ensure};
        let b = &m.body;
        let a = m.env.about.as_ref().context("missing about")?;
        let pr = a.pr.filter(|&n| n > 0).context("missing PR")?;
        let head = a
            .head
            .as_deref()
            .filter(|h| commit(h))
            .context("bad head")?;
        let signoff = m.env.kind == "evt.roles.signoff";
        ensure!(
            m.place.stream == hub::EVENTS
                && m.place.seq > 0
                && m.env.check().is_ok()
                && m.env
                    .sender
                    .strip_prefix("bridge.")
                    .is_some_and(hub::is_host)
                && b["repo"] == task.repo
                && b["pr"] == pr
                && b["head"] == head,
            "invalid review target"
        );
        let reviewer = match identity(m, task, signoff) {
            Ok(seat) => Some(seat),
            Err(_) if !signoff && b["verdict"] == "findings" => None,
            Err(why) => anyhow::bail!(why),
        };
        let verified = reviewer.is_some();
        // Compare complete checkout answers, including fields omitted from
        // the round display. A bad stamp has only this key for duplicates.
        let mut stamp = m.env.fixed();
        stamp["id"] = Value::Null;
        let bytes = serde_json::to_vec(&(stamp, b))?;
        let text = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
        Ok(Self {
            seq: m.place.seq,
            origin: None,
            sender: m.env.sender.clone(),
            pr,
            head: head.into(),
            main: text("main"),
            reviewer,
            original: format!("{:x}", Sha256::digest(bytes)),
            model: text("model"),
            family: text("family"),
            effort: b["receipt_effort"]
                .as_str()
                .filter(|s| verified && !s.trim().is_empty())
                .map(str::to_owned),
            account: m.env.account.clone().filter(|_| verified),
            request: b["receipt_checkout"]["request"]
                .as_u64()
                .filter(|_| verified && !signoff),
            signoff_request: b["request"].as_u64().filter(|_| signoff),
            verdict: text("verdict"),
            worst: Severity::deserialize(&b["worst"])
                .ok()
                .filter(|_| b["verdict"] == "findings"),
            evidence: line(&text("evidence")),
            base: b["review_base"].as_str().map(str::to_owned),
        })
    }
}

pub(crate) struct Checked<'a> {
    pub change: Change,
    pub receipts: Vec<Receipt>,
    /// What each of them was read from. A place can be of two EVTs.
    sources: Vec<&'a Seen>,
    pub signed: bool,
    /// The newest objection of an architect at this head, with no later signoff
    /// that counts here and for the lander.
    pub withheld: Option<&'a Withheld>,
    /// A signoff came after that objection, and the lander did not count it.
    pub signoff_refused: bool,
    /// A signoff at this head earns no credit, since EVT lost a place that
    /// could hold an earlier copy.
    pub signoff_unproved: bool,
    /// This visit's findings from the reviewers that were asked, oldest first.
    pub objections: Vec<&'a Seen>,
    pub conflict: bool,
    /// The place of the newest finding, if no later clean receipt that the
    /// matched rule takes answers it.
    pub open_finding: Option<u64>,
    /// The newest place of a credited receipt or signoff at this head.
    pub newest: At,
    /// The receipts of this PR that an own request asked for, at any head,
    /// oldest first.
    past: Vec<&'a Seen>,
    /// The places of those of an earlier head that count here, since this head only
    /// mends its small findings, each with that head.
    mended: Vec<(At, &'a str)>,
    /// The receipts whose reviewer's family may review this change.
    credit: Vec<&'a Seen>,
    requests: &'a BTreeMap<u64, Request>,
}

impl Proofs {
    /// Find the EVT of each answer and objection that an earlier version saved
    /// without it, and of the Ready that each request rests on.
    pub async fn date(
        &mut self,
        hub: &dyn Hub,
        task: &Task,
        history: &crate::review::History,
        saved: Option<Time>,
    ) -> anyhow::Result<()> {
        self.date_reads(hub, saved).await?;
        for r in self.requests.values_mut().filter(|r| r.origin.is_none()) {
            r.origin = history.ready_origin(hub, &r.head, r.visit).await?;
        }
        for (id, s) in &mut self.seen {
            if s.origin.is_none() {
                let same = |m: &Message| match crate::events::fact(m) {
                    Ok(crate::events::Fact::Receipt(t, there)) => t == *task && s.says(&there),
                    _ => false,
                };
                let found = Origin::of_event(hub, s.seq, id, same).await?;
                s.origin = Some(found);
            }
        }
        for (id, o) in &mut self.withheld {
            o.date(hub, id, Some(task)).await?;
        }
        for (role, seen) in &mut self.observed {
            if seen.at > 0 && seen.origin.is_none() {
                let left = Origin::left(hub, seen.at, saved).await?;
                let (worker, available) = (task.worker(role), seen.available);
                // Only a statement of its binding makes a worker available. One that
                // does not fit the binding leaves it unavailable.
                let same = |m: &Message| match crate::events::fact(m) {
                    Ok(crate::events::Fact::Seat(w)) => {
                        w == worker && (!available || m.body["state"] == "bound")
                    }
                    _ => false,
                };
                seen.origin = Some(match left {
                    Some(gone) => gone,
                    None => Origin::of_place(hub, &["evt.bridge.seat"], seen.at, same).await?,
                });
            }
        }
        Ok(())
    }

    /// Whether the task is known to have had an event in this EVT.
    pub fn noted(&self, evt: &Origin) -> bool {
        self.evts.iter().any(|old| old.same_evt(evt))
    }

    /// Whether none is kept, as in a row of an earlier version.
    pub fn none_noted(&self) -> bool {
        self.evts.is_empty()
    }

    /// Keep that the task had an event in this EVT. True if that is new.
    pub fn note(&mut self, evt: Option<Origin>) -> bool {
        let new = evt.filter(|evt| evt.same_evt(evt) && !self.noted(evt));
        self.evts.extend(new);
        new.is_some()
    }

    /// Find the EVT of each request's trigger. A history read that names no EVT
    /// proves nothing, so today's is read again.
    async fn date_reads(&mut self, hub: &dyn Hub, saved: Option<Time>) -> anyhow::Result<()> {
        for (&note, &at) in &self.request_at {
            if self.request_in.contains_key(&note) {
                continue;
            }
            let found = match Origin::left(hub, at, saved).await? {
                Some(gone) => Some(gone),
                // The note went out right after its trigger.
                None => {
                    let today = Origin::today(hub).await?;
                    let sent = hub.read_at(&Place::new(hub::NOTES, note)).await?;
                    let sent = sent.and_then(|m| m.accepted_at());
                    match sent {
                        Some(at) if today.since(at) => Some(today),
                        sent => sent.map(|_| Origin::GONE),
                    }
                }
            };
            if let Some(origin) = found {
                self.request_in.insert(note, origin);
            }
        }
        self.history.clear();
        self.reads.retain(|r| r.origin.is_some());
        Ok(())
    }

    /// Keep an architect's objection.
    pub fn withhold(&mut self, id: &str, said: Withheld) {
        self.withheld.entry(id.into()).or_insert(said);
    }

    /// The newest objection of an architect at this head after that EVT place,
    /// whether or not a later signoff answers it.
    pub fn withheld(&self, pr: u64, head: &str, after: At) -> Option<&Withheld> {
        let here =
            |o: &&Withheld| o.head == head && o.at().newer(&after) && o.pr.is_none_or(|n| n == pr);
        let all = self.withheld.values().filter(here);
        all.reduce(|a, b| if a.at().newer(&b.at()) { a } else { b })
    }

    /// What this role said against the head at a place that an earlier version saved
    /// alone. Those have to be dated first. If two EVTs each have such a word there,
    /// or none is known, it is none of them.
    pub fn said(&self, pr: u64, head: &str, role: &str, seq: u64) -> Named {
        let mut found: Vec<_> = if role == ARCHITECT {
            let held = self.withheld.values();
            held.filter(|o| o.seq == seq && o.head == head)
                .map(Withheld::named)
                .collect()
        } else {
            let seen = self.seen.values();
            seen.filter(|s| s.seq == seq && s.pr == pr && s.head == head)
                .filter(|s| s.role() == Some(role))
                .map(Seen::named)
                .collect()
        };
        match found.pop() {
            Some(one) if found.is_empty() => one,
            _ => Named {
                at: At {
                    seq,
                    origin: Some(Origin::GONE),
                },
                what: String::new(),
            },
        }
    }

    /// The findings at this head that a send-back's note names. One
    /// whose heading fits another as well is not taken to be named.
    pub fn named_in(&self, note: &str, pr: u64, head: &str) -> Vec<Named> {
        // A quoted line begins with its mark, so none can pass for a heading.
        let named = |s: &&Seen| {
            let Some(seat) = &s.reviewer else {
                return false;
            };
            let start = format!("Findings from {} (", seat.written());
            let end = format!("), receipt at EVT {}:", s.seq);
            let mut models = note.lines().filter_map(|l| {
                let rest = l.strip_prefix(&start)?;
                rest.strip_suffix(&end)
            });
            models.any(|model| single_line(&s.model, model.len()) == model)
        };
        let all = self.seen.values();
        let found: Vec<_> = all
            .filter(|s| s.pr == pr && s.head == head && s.verdict == "findings")
            .filter(named)
            .collect();
        let one = found.iter().filter(|s| {
            let alike = |o: &&&Seen| o.seq == s.seq && o.reviewer == s.reviewer;
            found.iter().filter(alike).count() == 1
        });
        one.map(|s| s.named()).collect()
    }

    /// Keep `evidence_bytes` of the evidence for a later round.
    pub fn record(&mut self, id: &str, mut seen: Seen, evidence_bytes: usize) {
        self.note(seen.origin);
        seen.evidence = bound(seen.evidence, evidence_bytes);
        if let Some(old) = self.seen.get_mut(id) {
            let mut copy = seen;
            // `original` covers the whole evidence. The part kept differs
            // between exact copies once its setting has changed.
            copy.evidence.clone_from(&old.evidence);
            // A row from before this field lacks it. `original` covers it too.
            old.signoff_request = old.signoff_request.or(copy.signoff_request);
            copy.signoff_request = old.signoff_request;
            old.worst = old.worst.or(copy.worst);
            copy.worst = old.worst;
            let first = if old.at().newer(&copy.at()) {
                copy.at()
            } else {
                old.at()
            };
            (copy.seq, copy.origin) = (old.seq, old.origin);
            if old != &copy {
                if old.signoff() || copy.signoff() {
                    self.conflict = true;
                } else {
                    self.review_conflicts.insert(old.target());
                    self.review_conflicts.insert(copy.target());
                }
            }
            (old.seq, old.origin) = (first.seq, first.origin);
        } else {
            // Two EVTs can each give the same place.
            let same = |s: &Seen| s.at().same_place(&seen.at());
            self.conflict |= self.seen.values().any(same);
            self.seen.insert(id.into(), seen);
        }
    }

    /// An earlier copy of this original has already been folded.
    fn has_earlier(&self, seen: &Seen, cutoff: u64) -> bool {
        self.seen
            .values()
            .any(|s| s.seq <= cutoff && s.same_original(seen))
    }

    /// The EVT place that triggered this request NOTE.
    pub(crate) fn request_place(&self, note: u64) -> Option<At> {
        let seq = *self.request_at.get(&note)?;
        Some(At::of(seq, self.request_in.get(&note).copied()))
    }

    fn needs(&self, id: &str, s: &Seen, settings: &LandingSettings) -> Option<Unproved> {
        let cutoff = s.revoked_before(settings)?;
        if self.has_earlier(s, cutoff) {
            return None;
        }
        let asked = s.request.or(s.signoff_request);
        let asked = asked.and_then(|q| self.request_place(q));
        let mut parts = Vec::new();
        match asked {
            Some(at) if one_evt(at.origin, s.origin) => parts.push((at.seq, s.origin)),
            _ => {
                // Its own can still be read, and hold more than this proof needs.
                // What is missing of another must not keep that from being read.
                parts.push((0, s.origin));
                let since = asked.and_then(|at| at.origin);
                let between = self.evts.iter().filter(|evt| {
                    s.origin.is_some_and(|own| own.remade_since(evt))
                        && since.is_none_or(|since| evt.remade_since(&since))
                });
                parts.extend(between.map(|evt| (0, Some(*evt))));
                // One of which no EVT is known leaves a gap that nothing fills.
                parts.extend(asked.map(|at| (at.seq, at.origin)));
            }
        }
        parts.into_iter().find_map(|(from, evt)| {
            let mut all = self.reads.iter();
            let done = all.find(|r| r.from == from && one_evt(r.origin, evt));
            let read = done.map_or(from, |r| r.read.through);
            let gap = if one_evt(evt, evt) {
                done.and_then(|r| r.read.gap)
            } else {
                Some(from + 1)
            };
            (read < cutoff).then(|| Unproved {
                id: id.to_owned(),
                seq: s.seq,
                evt,
                from,
                read,
                cutoff,
                gap,
            })
        })
    }

    /// Proofs that earn no credit until their history has been read.
    pub fn unproved(&self, settings: &LandingSettings) -> Vec<Unproved> {
        self.seen
            .iter()
            .filter_map(|(id, s)| self.needs(id, s, settings))
            .collect()
    }

    /// Fold the proofs found by reading this EVT on from `from` through
    /// `through`, or up to the first place that could not be read.
    pub fn folded(
        &mut self,
        (from, origin): (u64, Option<Origin>),
        through: u64,
        gap: Option<u64>,
        found: Vec<(String, Seen)>,
        evidence_bytes: usize,
    ) {
        for (id, seen) in found {
            self.record(&id, seen, evidence_bytes);
        }
        let through = gap.map_or(through, |at| at - 1);
        self.reads
            .retain(|r| r.from != from || !one_evt(r.origin, origin));
        self.reads.push(Stretch {
            from,
            origin,
            read: Read { through, gap },
        });
    }

    /// Whether this proof has not been reported before.
    pub fn report(&mut self, id: &str) -> bool {
        self.reported.insert(id.to_owned())
    }

    pub fn mark_conflict(&mut self, signoff: bool, targets: &[(u64, String)]) {
        if signoff {
            self.conflict = true;
        } else {
            self.review_conflicts.extend(targets.iter().cloned());
        }
    }

    /// A request NOTE went out, triggered by this EVT place.
    pub fn requested(&mut self, seq: u64, trigger: At) {
        self.note(trigger.origin);
        let old = self.request_place(seq);
        if old.is_some_and(|old| !old.newer(&trigger)) {
            return;
        }
        self.request_at.insert(seq, trigger.seq);
        match trigger.origin {
            Some(origin) => self.request_in.insert(seq, origin),
            None => self.request_in.remove(&seq),
        };
    }

    pub fn sent(
        &mut self,
        seq: u64,
        trigger: At,
        head: &str,
        visit: At,
        worker: &Worker,
        binding: &Binding,
    ) {
        self.requested(seq, trigger);
        let r = Request {
            visit: visit.seq,
            origin: visit.origin,
            head: head.into(),
            worker: worker.clone(),
            binding: binding.clone(),
        };
        // What is known of its EVT can differ. That is no other request.
        let old = self.requests.insert(seq, r.clone());
        let old = old.map(|old| Request {
            origin: r.origin,
            ..old
        });
        self.conflict |= old.is_some_and(|old| old != r);
    }

    /// The NOTE place of the newest review request that went out, or 0.
    pub fn last_request(&self) -> u64 {
        self.requests.keys().next_back().copied().unwrap_or(0)
    }

    /// The NOTE place of the newest request to this reviewer for a visit.
    pub fn newest_request(&self, worker: &Worker, head: &str, visit: u64) -> Option<u64> {
        let mut newest = self.requests.iter().rev();
        newest
            .find(|(_, r)| r.worker == *worker && r.head == head && r.visit == visit)
            .map(|(seq, _)| *seq)
    }

    pub(crate) fn request_for(
        &self,
        visit: &crate::review::Visit,
    ) -> Option<(u64, At, &Worker, &Binding)> {
        self.requests
            .iter()
            .rev()
            .find(|(_, r)| r.head == visit.head && visit.holds(r.visit()))
            .map(|(&seq, r)| (seq, r.visit(), &r.worker, &r.binding))
    }

    /// A controller repeat keeps its predecessor's worker, binding, head
    /// and visit. Its decision supersedes the stall, so use the sent proofs
    /// to find the preceding request even after the stall is retired.
    pub(crate) fn before_repeat(&self, note: u64) -> Option<u64> {
        let repeat = self.requests.get(&note)?;
        self.requests
            .range(..note)
            .rev()
            .find(|(_, request)| *request == repeat)
            .map(|(&seq, _)| seq)
    }

    /// Whether any recorded review or signoff from `seat` for `(pr, head)` arrived after `after`.
    pub fn has_answer(&self, pr: u64, head: &str, seat: &Seat, after: At) -> bool {
        let expected = match seat {
            Seat::Topic { name, .. } => Seat::Control { name: name.clone() },
            other => other.clone(),
        };
        self.seen.values().any(|s| {
            s.pr == pr
                && s.head == head
                && s.reviewer.as_ref() == Some(&expected)
                && s.at().newer(&after)
        })
    }

    /// How many receipts of this reviewer answer the request NOTEs at these
    /// places, with those that earn no credit. With `target`, only those for
    /// that PR and head.
    pub fn answers(&self, requests: &[u64], reviewer: &Seat, target: Option<(u64, &str)>) -> usize {
        let ours = |s: &&Seen| {
            s.reviewer.as_ref() == Some(reviewer)
                && target.is_none_or(|t| t == (s.pr, s.head.as_str()))
                && s.request.is_some_and(|q| requests.contains(&q))
        };
        self.seen.values().filter(ours).count()
    }

    // The decision proved this reservation was accepted. Keep treating it
    // as a binding while the bridge document catches up, even if the
    // current stage has already been replaced by a wait or another stage.
    pub fn restore(&self, snapshot: &mut crate::Snapshot) {
        for r in self.requests.values() {
            if snapshot.pending.get(&r.worker) == Some(&r.binding) {
                snapshot.pending.remove(&r.worker);
                let history = snapshot.workers.entry(r.worker.clone()).or_default();
                history.written.insert(r.binding.number, r.binding.clone());
                history.current = Some(r.binding.clone());
                // Bound in this lifetime, whatever the bridge cleared before.
                history.cleared = false;
                history.set_aside = false;
                history.last_number = r.binding.number;
                history.hosts.insert(r.binding.host.clone());
            }
        }
    }

    pub fn seat(&mut self, m: &Message, at: At, worker: &Worker, history: Option<&crate::History>) {
        // A proposed number cannot become evidence later when a bind writes.
        let v = &m.body;
        // Also of a binding that another has followed: a receipt of its turns
        // can still come.
        if v["state"] == "bound"
            && v["role"] == "reviewer"
            && let Some(b) = v["binding"]["number"]
                .as_u64()
                .and_then(|n| history?.written.get(&n))
            && v["host"] == b.host
            && m.env.sender.strip_prefix("bridge.") == Some(&b.host)
            && v["effort"].as_str() != b.effort.as_deref()
        {
            self.contradicted.insert((worker.role.clone(), b.number));
        }
        // Activity does not change a binding. A release is for one
        // particular copy, often the predecessor on another host.
        let current = history.and_then(|h| h.current.as_ref());
        let relevant = match v["state"].as_str() {
            Some("released") => current.is_some_and(|b| {
                v["binding"]["number"] == b.number
                    && v["binding"]["host"] == b.host
                    && v["host"] == b.host
            }),
            Some("bound") => {
                current.is_some_and(|b| v["binding"]["number"] == b.number && v["host"] == b.host)
            }
            Some("cleared") => true,
            _ => false,
        };
        if !relevant {
            return;
        }
        let observation = history.and_then(|history| {
            let b = history.current.as_ref()?;
            // The event states the effort beside its binding, not in it.
            let mut stated = serde_json::from_value::<Binding>(v["binding"].clone()).ok()?;
            stated.effort = stated.effort.or_else(|| b.effort.clone());
            if history.cleared
                || history.observed != Some(b.number)
                || v["state"] != "bound"
                || v["role"] != "reviewer"
                || v["seat"] != worker.parts()
                || m.env.sender.strip_prefix("bridge.") != Some(&b.host)
                || v["host"] != b.host
                || v["account"] != json!(b.account)
                || v["model"] != json!(b.model)
                || stated != *b
            {
                return None;
            }
            let family = v["family"].as_str()?;
            let effort = v["effort"].as_str()?;
            Some(SeatEffort {
                binding: b.clone(),
                family: family.into(),
                effort: effort.into(),
                conflict: b.effort.as_deref() != Some(effort),
            })
        });
        let record = self.observed.entry(worker.role.clone()).or_default();
        // The last relevant event controls availability. An older contradictory
        // observation still disqualifies this binding on delayed delivery.
        if let Some(old) = &mut record.evidence
            && let Some(new) = &observation
            && old.binding == new.binding
        {
            old.conflict |= new.conflict || old.effort != new.effort || old.family != new.family;
        }
        if at.newer(&record.at()) {
            (record.at, record.origin) = (at.seq, at.origin);
            record.number = v["binding"]["number"]
                .as_u64()
                .filter(|_| v["state"] != "cleared");
            record.available = observation.is_some();
            if let Some(new) = observation
                && record
                    .evidence
                    .as_ref()
                    .is_none_or(|old| old.binding != new.binding)
            {
                record.evidence = Some(new);
            }
        }
    }

    /// The effort of this binding by the bridge's document, unless an event of
    /// the bridge said otherwise.
    fn bound_effort<'a>(&self, w: &Worker, b: &'a Binding) -> Option<&'a String> {
        let contradicted = self.contradicted.contains(&(w.role.clone(), b.number))
            || self
                .observed
                .get(&w.role)
                .and_then(|r| r.evidence.as_ref())
                .is_some_and(|e| e.binding == *b && e.conflict);
        b.effort.as_ref().filter(|_| !contradicted)
    }

    /// Whether this binding is in force and not released, at an effort that the
    /// bridge acknowledged.
    pub fn holds(&self, w: &Worker, b: &Binding, snapshot: &crate::Snapshot) -> bool {
        self.bound_effort(w, b).is_some()
            && snapshot.workers.get(w).is_some_and(|h| {
                !h.cleared && h.observed == Some(b.number) && h.current.as_ref() == Some(b)
            })
    }

    /// The effort that the bridge acknowledged for the binding in force. Its
    /// document has it, and its seat event has to agree once that is here.
    pub fn effort(
        &self,
        w: &Worker,
        b: &Binding,
        family: &str,
        snapshot: &crate::Snapshot,
    ) -> Fact<String> {
        let stated = self.observed.get(&w.role).filter(|r| {
            r.number == Some(b.number) || r.evidence.as_ref().is_some_and(|e| e.binding == *b)
        });
        let agrees = stated.is_none_or(|r| {
            r.available
                && r.evidence.as_ref().is_some_and(|e| {
                    e.binding == *b && e.family == family && Some(&e.effort) == b.effort.as_ref()
                })
        });
        self.bound_effort(w, b)
            .filter(|_| agrees && self.holds(w, b, snapshot))
            .map_or_else(
                || Fact::Unknown("no matching current bridge seat effort".into()),
                |effort| Fact::Known(effort.clone()),
            )
    }

    /// The effort that a receipt states, where the binding that its request was
    /// sent to ran at that same effort.
    fn receipt_effort(&self, s: &Seen) -> Fact<String> {
        let Some(stated) = &s.effort else {
            return Fact::Unknown("not recorded".into());
        };
        let request = s.request.and_then(|q| self.requests.get(&q));
        let bound = request.and_then(|r| self.bound_effort(&r.worker, &r.binding));
        if bound == Some(stated) {
            Fact::Known(stated.clone())
        } else {
            Fact::Unknown(format!("the receipt's {stated} is not that of its binding"))
        }
    }

    pub fn has_review_receipt(&self, pr: u64) -> bool {
        self.seen
            .values()
            .any(|s| s.pr == pr && matches!(s.reviewer, Some(Seat::Worker { .. })))
    }

    /// With `carry`, also judge what the lander may count (#2409): receipts
    /// after that place whatever `main` they saw, and those of the head
    /// reviewed before this one as if a merge carried them. No signoff through
    /// `signoff_after` counts.
    ///
    /// The review of a head counts at the next one too if that only mends its small
    /// findings (#9086), but not through the place where the lander `denied` it.
    #[allow(clippy::too_many_arguments)]
    pub fn check<'a>(
        &'a self,
        task: &Task,
        c: &Candidate,
        history: &crate::review::History,
        (rules, snapshot): (&crate::Rules, &crate::Snapshot),
        settings: &LandingSettings,
        main: Option<&str>,
        carry: Option<At>,
        signoff_after: At,
        (mending, denied): (Option<&Mending>, At),
    ) -> Result<Checked<'a>, String> {
        if self.conflict {
            return Err("conflicting review evidence".into());
        }
        let contributors = history.writers.contributors()?;
        let after = history.evidence_after();
        let visit = history.visit();
        let mut past = Vec::new();
        let mut given = Vec::new();
        let mut objections = Vec::new();
        let mut signers = BTreeSet::new();
        let mut answered = BTreeMap::new();
        let mut revoked = BTreeSet::new();
        let mut unrequested = BTreeSet::new();
        let mut findings = Vec::new();
        let mut earlier_findings = Vec::new();
        let mut signed_at = At::default();
        let mut newest = At::default();
        let mut last_signoff = At::default();
        let mut signoff_unproved = false;
        let mut conflict = false;
        let mut split = BTreeSet::new();
        let receipt = |s: &Seen, seat: String, how: Carry, passed: Option<At>| Receipt {
            seq: s.seq,
            seat,
            family: s.family.clone(),
            model: s.model.clone(),
            effort: self.receipt_effort(s),
            runtime: Fact::Unknown("not recorded by receipt".into()),
            verdict: s.verdict.clone(),
            // A later writing turn revokes stage credit, while the
            // original finding still sets the cutoff and round history.
            proof: ProofFact::Proven {
                kind: Proof::Bridge,
                note: None,
            },
            main: match (main, passed) {
                (Some(main), _) if s.main == main => MainFact::Current,
                // Possible, not proved. A stage that needs current `main`
                // takes no receipt while `main` is unknown.
                (_, Some(after)) if s.at().newer(&after) => MainFact::Disjoint,
                _ => MainFact::NotCarried("requires current main".into()),
            },
            carry: how,
        };
        // The first copy of an original counts, also across a remade EVT.
        for (id, s) in in_order(&self.seen, |(_, s)| s.at()) {
            if s.pr != c.pr {
                continue;
            }
            // Keep the earliest EVT place even when revocation excludes
            // that original and a later copy carries a new event ID. A
            // checkout answer is keyed by its request below; a signoff or
            // an unverified finding only by its original.
            if s.request.is_none() && !s.original.is_empty() && !unrequested.insert(&s.original) {
                continue;
            }
            // Without its history this could be a copy of a revoked original.
            // It earns no credit, but a finding still ends earlier credit.
            let needs = self.needs(id, s, settings);
            let here = s.head == c.head && s.at().newer(&after);
            let unproved = needs.is_some();
            if unproved && s.verdict != "findings" {
                signoff_unproved |= here && s.signoff() && needs.is_some_and(|u| u.gap.is_some());
                continue;
            }
            let answer = s.request.map(|q| (&s.sender, &s.head, q));
            if settings.revoked(&s.sender, s.seq) {
                revoked.extend(answer);
                continue;
            }
            if answer.is_some_and(|key| revoked.contains(&key)) {
                continue;
            }
            // A verified checkout has one answer for this target, even if
            // our request or binding history cannot give that answer credit.
            if let Some(q) = s.request
                && let Some(previous) = answered.insert((&s.head, q), &s.original)
            {
                // A return push needs fresh credit, but cannot repair two
                // contradictory answers for this PR and head.
                if previous.is_empty() || previous != &s.original {
                    conflict |= s.head == c.head;
                    split.insert(&s.head);
                }
                continue;
            }
            // The target and bridge authenticate the finding independently
            // of any stage credit. A copied answer retains its first place.
            if s.verdict == "findings" {
                if here {
                    findings.push(s.at());
                } else if s.head != c.head {
                    earlier_findings.push(s);
                }
            }
            let Some(reviewer) = s.reviewer.as_ref().filter(|_| !unproved) else {
                continue;
            };
            let key = reviewer.key()?;
            if contributors.contains(&key) {
                continue;
            }
            if let Seat::Control { name } = reviewer {
                if here && s.base.is_none() && s.architect(rules, name) {
                    signers.insert(s.family.clone());
                    last_signoff = s.at();
                    if s.at().newer(&signoff_after) {
                        signed_at = s.at();
                        newest = newest.or_newer(s.at());
                    }
                }
                continue;
            }
            let Some(request) = s.request.and_then(|q| self.requests.get(&q)) else {
                continue;
            };
            let b = &request.binding;
            if snapshot
                .workers
                .get(&request.worker)
                .is_none_or(|h| h.cleared || h.written.get(&b.number) != Some(b))
                || &request.worker.seat() != reviewer
                || request.head != s.head
                || b.account != s.account
                || b.model.as_ref() != Some(&s.model)
                || s.sender.strip_prefix("bridge.") != Some(&b.host)
                || rules.family(&s.model).ok() != Some(s.family.as_str())
                || s.base.is_some()
            {
                continue;
            }
            past.push(s);
            if !here || !visit.as_ref().is_some_and(|v| v.holds(request.visit())) {
                continue;
            }
            if s.verdict == "findings" {
                objections.push(s);
            }
            newest = newest.or_newer(s.at());
            given.push((receipt(s, key, Carry::Exact, carry), s));
        }
        let split = |head: &String| {
            split.contains(head) || self.review_conflicts.contains(&(c.pr, head.clone()))
        };
        let mending = mending.filter(|m| {
            m.pr == c.pr
                && m.next.as_ref() == Some(&c.head)
                && !c.area.needs_read()
                && c.class.risk != crate::class::Risk::Sensitive
        });
        // Back from the newest head to the first whose findings are read again. One
        // that the author was not told of is not mended.
        let mended_heads: Vec<&String> = mending
            .iter()
            .flat_map(|m| m.heads.iter().rev())
            .take_while(|(head, told)| {
                let mut found = earlier_findings.iter().filter(|s| s.head == *head);
                let small = |s: &&Seen| {
                    !repeats(rules.review.as_ref(), s.worst)
                        && told.iter().any(|t| t.is(&s.named()))
                };
                !split(head) && found.all(small)
            })
            .map(|(head, _)| head)
            .collect();
        earlier_findings.retain(|s| !mended_heads.contains(&&s.head));
        let mut mended = Vec::new();
        for s in &past {
            if mended_heads.contains(&&s.head) && s.at().newer(&denied) {
                let key = s.reviewer.as_ref().ok_or("missing reviewer")?.key()?;
                // The policy's `carry` names proofs of Git, which this does not need.
                let mut r = receipt(s, key, Carry::Exact, Some(denied));
                r.verdict = "clean".into();
                given.push((r, *s));
                mended.push((s.at(), s.head.as_str()));
            }
        }
        // They are in the order of their EVT, which tells what is newest.
        let found_here = findings.last().copied();
        let mut found_before = None;
        if let Some(after) = carry
            && let Some(old) = past.iter().rev().find(|s| s.head != c.head)
            && !split(&old.head)
        {
            found_before = earlier_findings.last().map(|s| s.at());
            for s in past
                .iter()
                .filter(|s| s.head == old.head && s.at().newer(&after))
                .filter(|s| !mended_heads.contains(&&s.head))
            {
                let key = s.reviewer.as_ref().ok_or("missing reviewer")?.key()?;
                given.push((receipt(s, key, Carry::Merge, carry), *s));
            }
        }
        given = in_order(given, |(_, s)| s.at());
        // The judge knows no EVT, so it gets numbers that have the same order.
        let last_finding = match (found_here, found_before) {
            (Some(here), Some(before)) => Some(here.or_newer(before)),
            (here, before) => here.or(before),
        };
        let numbers = ranks(given.iter().map(|(_, s)| s.at()).chain(last_finding));
        let number = |at: At| {
            let mut all = numbers.iter();
            all.find(|(n, _)| n.is(&at))
                .map_or(at.seq, |(_, rank)| *rank)
        };
        for (receipt, s) in &mut given {
            receipt.seq = number(s.at());
        }
        let last_finding = last_finding.map(number);
        let (receipts, sources): (Vec<_>, Vec<_>) = given.into_iter().unzip();
        let withheld = self.withheld(c.pr, &c.head, after);
        let withheld = withheld.filter(|o| o.at().newer(&signed_at));
        let signoff_refused = withheld.is_some_and(|o| last_signoff.newer(&o.at()));
        let signed = signed_at.seq > 0 && withheld.is_none();
        let change = Change {
            labels: snapshot.labels.get(task).cloned(),
            repo: Fact::Known(task.repo.clone()),
            authors: Fact::Known(c.writers.iter().cloned().collect()),
            contributors: Fact::Known(contributors.into_iter().collect()),
            signers: Fact::Known(signers.into_iter().collect()),
            class: Fact::Known(c.class.complexity.text()),
            risk: Fact::Known(c.class.risk.text()),
            last_finding: Fact::Known(last_finding),
        };
        // A receipt of a family that wrote the change earns credit only where a
        // stage of the policy says so.
        let applies = rules
            .review
            .as_ref()
            .map(|policy| (policy, possible(policy, &change, &Tuning::default())));
        let earns = |s: &Seen| {
            !c.writers.contains(&s.family)
                || applies.as_ref().is_some_and(|(policy, rules)| {
                    let Some(Seat::Worker { role, .. }) = &s.reviewer else {
                        return false;
                    };
                    policy.writers_in_role(rules, role, &s.family, &s.model) == Some(true)
                })
        };
        let credit = past.iter().copied().filter(|s| earns(s)).collect();
        // Only a review that the lander would count answers a finding (#3537),
        // and one of the earlier head says nothing of one at this head (#3314).
        let policy = rules.review.as_ref();
        let open = |found: Option<At>, exact: bool| {
            let answers = |r: &Receipt, s: &Seen, at: &At| {
                s.at().newer(at)
                    && (!exact || r.carry == Carry::Exact)
                    && takes(policy, &change, r, &Tuning::default())
            };
            let answered = |at: &At| {
                receipts
                    .iter()
                    .zip(&sources)
                    .any(|(r, s)| answers(r, s, at))
            };
            found.filter(|at| !answered(at)).map(|at| at.seq)
        };
        let open_finding = open(found_here, true).or_else(|| open(found_before, false));
        Ok(Checked {
            change,
            receipts,
            sources,
            signed,
            withheld,
            signoff_refused,
            signoff_unproved,
            objections,
            open_finding,
            newest,
            conflict: conflict || self.review_conflicts.contains(&(c.pr, c.head.clone())),
            past,
            mended,
            credit,
            requests: &self.requests,
        })
    }
}

impl Checked<'_> {
    /// The newest earlier head whose review one of these receipts is, by the judge's
    /// number, where this head only mends its small findings.
    pub fn mended(&self, taken: &[u64]) -> Option<&str> {
        let given = self.receipts.iter().zip(&self.sources).rev();
        let mut taken = given.filter(|(r, _)| taken.contains(&r.seq));
        taken.find_map(|(_, s)| {
            let mut all = self.mended.iter();
            all.find(|(at, _)| at.is(&s.at())).map(|(_, head)| *head)
        })
    }

    /// A clean receipt for one of these requests that the current policy takes.
    pub fn clean_for(&self, notes: &[u64], rules: &crate::Rules, tuning: &Tuning) -> bool {
        !self.conflict
            && self.receipts.iter().zip(&self.sources).any(|(r, s)| {
                r.carry == Carry::Exact
                    && r.verdict == "clean"
                    && self.credit.contains(s)
                    && s.request.is_some_and(|seq| notes.contains(&seq))
                    && takes(rules.review.as_ref(), &self.change, r, tuning)
            })
    }

    /// The `main` in the checkout of the newest review that counts here and
    /// came after this place. It proves nothing of `main` now.
    pub fn checkout_main(&self, after: At) -> Option<String> {
        let counts = |s: &&&Seen| s.at().newer(&after) && self.credit.contains(*s);
        let seen = self.sources.iter().filter(counts);
        let newest = seen.reduce(|a, b| if b.at().newer(&a.at()) { b } else { a })?;
        Some(newest.main.clone())
    }

    /// The receipts whose request is at or before this NOTE place, or not known,
    /// by the number that each has for the judge.
    pub fn requested_through(&self, through: u64) -> BTreeSet<u64> {
        let given = self.receipts.iter().zip(&self.sources);
        given
            .filter(|(_, s)| s.request.is_none_or(|q| q <= through))
            .map(|(r, _)| r.seq)
            .collect()
    }

    pub fn latest(&self, seat: &Seat, head: &str, binding: &Binding) -> Option<u64> {
        self.past
            .iter()
            .filter(|s| s.head == head && s.reviewer.as_ref() == Some(seat))
            .filter_map(|s| s.request)
            .filter(|q| self.requests.get(q).is_some_and(|r| &r.binding == binding))
            .max()
    }

    /// Whether this reviewer has a receipt of this visit after that EVT place.
    pub fn answered_after(&self, reviewer: &Seat, at: At) -> bool {
        let key = reviewer.key().ok();
        let mut given = self.receipts.iter().zip(&self.sources);
        given.any(|(r, s)| {
            r.carry == Carry::Exact && s.at().newer(&at) && Some(&r.seat) == key.as_ref()
        })
    }

    /// Whether this reviewer gave one of these findings under this binding.
    pub fn found_by(&self, reviewer: &Seat, b: &Binding, findings: &[Named]) -> bool {
        let named = |s: &&&Seen| findings.iter().any(|f| f.is(&s.named()));
        let mut mine = self.past.iter().filter(named);
        mine.any(|s| {
            let request = s.request.and_then(|q| self.requests.get(&q));
            s.reviewer.as_ref() == Some(reviewer) && request.is_some_and(|r| &r.binding == b)
        })
    }

    /// The round in which this reviewer answers a dispute of these findings of
    /// its own, at the head where it found them.
    pub fn stamp_dispute(
        &self,
        reviewer: &Seat,
        c: &Candidate,
        task: &Task,
        findings: &[Named],
    ) -> Value {
        let mine = self
            .past
            .iter()
            .filter(|s| s.reviewer.as_ref() == Some(reviewer));
        let heads: BTreeSet<_> = mine.clone().map(|s| &s.head).collect();
        let disputed: Vec<_> = mine
            .filter(|s| s.head == c.head && findings.iter().any(|f| f.is(&s.named())))
            .copied()
            .collect();
        match disputed.last() {
            Some(latest) => round(heads.len() + 1, latest, disputed.clone(), c, task),
            None => json!({"round":1}),
        }
    }

    pub fn stamp(&self, reviewer: &Seat, c: &Candidate, task: &Task) -> Value {
        let mut mine = self
            .past
            .iter()
            .filter(|s| s.reviewer.as_ref() == Some(reviewer) && s.head != c.head);
        let heads: BTreeSet<_> = mine.clone().map(|s| &s.head).collect();
        let Some(latest) = mine.next_back() else {
            return json!({"round":1});
        };
        let found = self.past.iter().copied();
        let found = found.filter(|s| s.head == latest.head && s.verdict == "findings");
        round(heads.len() + 1, latest, found.collect(), c, task)
    }
}

/// A round after the first, with the findings that it is to check, oldest first.
fn round(n: usize, latest: &Seen, findings: Vec<&Seen>, c: &Candidate, task: &Task) -> Value {
    let findings: Vec<_> = findings
        .iter()
        .take(6) // note.review.v2 holds at most six.
        .map(|s| {
            json!({"seq":s.seq,"reviewer":s.reviewer,
            "link":format!("{}#{}",task.repo,c.pr),"text":s.evidence})
        })
        .collect();
    json!({"round":n,"earlier":latest.head,"earlier_scope":[latest.main,latest.base],"findings":findings})
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";

    fn finding(role: &str, origin: Origin) -> Seen {
        let seat = json!({"kind":"worker","role":role,"repo":"demo","issue":12});
        serde_json::from_value(
            json!({"seq":53,"origin":origin,"sender":"bridge.host-b","pr":40,
            "head":HEAD,"main":HEAD,"reviewer":seat,"original":role,"model":"model-a",
            "family":"one","verdict":"findings","evidence":"P2"}),
        )
        .unwrap()
    }

    /// What an earlier version folded before it was replaced, at one place.
    #[test]
    fn a_note_tells_only_the_finding_that_its_heading_fits() {
        let today = Origin::of(hgl_ai_kit::Time::UNIX_EPOCH);
        let old = finding("review", Origin::GONE);
        let seat = old.reviewer.as_ref().unwrap().written();
        let note =
            format!("Sendback\n\nFindings from {seat} (model-a), receipt at EVT 53:\n\n> P2\n");
        let mut proofs = Proofs::default();
        proofs.seen.insert("old".into(), old.clone());
        assert_eq!(proofs.named_in(&note, 40, HEAD), [old.named()]);
        let quoted = format!("> {}", note.lines().nth(2).unwrap());
        assert!(proofs.named_in(&quoted, 40, HEAD).is_empty());

        // Another reviewer's is not told, also if both EVTs have gone.
        for origin in [today, Origin::GONE] {
            let other = finding("review-final", origin);
            proofs.seen.insert("other".into(), other.clone());
            assert_eq!(proofs.named_in(&note, 40, HEAD), [old.named()]);
            assert!(!old.named().is(&other.named()));
            assert_eq!(proofs.said(40, HEAD, "review", 53), old.named());
            assert_eq!(proofs.said(40, HEAD, "review-final", 53), other.named());
        }

        // A very old row has no digest, and both can say the same.
        let bare = |role| {
            let mut found = finding(role, Origin::GONE);
            found.original.clear();
            found
        };
        let (first, last) = (bare("review"), bare("review-final"));
        assert!(first.named().is(&first.named()) && !first.named().is(&last.named()));
        let asked = |request| Seen {
            request: Some(request),
            ..first.clone()
        };
        assert!(!asked(7).named().is(&asked(9).named()));

        // The same reviewer at the same place: which one it was is not known.
        let mut again = finding("review", Origin::GONE);
        again.original = "again".into();
        proofs.seen.insert("again".into(), again.clone());
        assert!(proofs.named_in(&note, 40, HEAD).is_empty());
        let unknown = proofs.said(40, HEAD, "review", 53);
        for one in [&old, &again] {
            assert!(!unknown.is(&one.named()) && one.named().is(&one.named()));
        }
    }

    #[test]
    fn an_objection_to_one_head_is_none_to_another() {
        let against = |head: &str| -> Withheld {
            let origin = Origin::GONE;
            let said = json!({"seq":53,"origin":origin,"seat":"arch","repo":"demo","pr":40,
                "head":head,"text":"Withheld."});
            serde_json::from_value(said).unwrap()
        };
        let next = HEAD.replace('0', "1");
        let (first, second) = (against(HEAD), against(&next));
        let mut proofs = Proofs::default();
        proofs.withhold("first", first.clone());
        proofs.withhold("second", second.clone());
        let disputed = proofs.said(40, HEAD, ARCHITECT, 53);
        assert!(disputed.is(&first.named()) && !disputed.is(&second.named()));
    }
}
