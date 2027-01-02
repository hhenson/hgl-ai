use super::*;

/// Keep the judgement document beside the public status. The document is written
/// under the repository lease first; only on a new revision does `body` go to EVT.
#[derive(Clone, PartialEq)]
pub(super) struct Report {
    pub(super) judgement: Value,
    pub(super) body: Value,
    pub(super) stale: Option<String>,
}

/// Unchanged stale evidence for one open ask and when it first blocked it.
#[derive(Clone, PartialEq)]
pub(super) struct Stale {
    pr: u64,
    why: String,
    since: Option<Time>,
}

impl Report {
    pub(super) fn new(judgement: Value, body: Value, standing: &Standing) -> Self {
        let stale = if body["outcome"] == "not_ready" {
            standing.stale_evidence().map(str::to_owned)
        } else {
            None
        };
        Self {
            judgement,
            body,
            stale,
        }
    }
}

impl Lander {
    pub(super) async fn publish_status(&self, ask: &LandAsk, body: &Value) -> Result<()> {
        let event = Draft::new("evt.lander.status", body.clone())
            .id(format!("status-{}", hub::new_id()))
            .about(ask.about());
        let place = self.hub.publish(event).await?.place.seq;
        self.same_evt().await?;
        self.tail.fetch_max(place, Ordering::Relaxed);
        Ok(())
    }

    /// Write the judgement document under this held journal's lease, and only on a
    /// new revision publish `evt.lander.status`.
    pub(super) async fn publish_with(
        &self,
        journal: &Journal,
        ask: &LandAsk,
        report: &Report,
    ) -> Result<bool> {
        if journal
            .write_judgement(ask.pr, report.judgement.clone())
            .await?
            .is_none()
        {
            return Ok(false);
        }
        self.publish_status(ask, &report.body).await?;
        Ok(true)
    }

    async fn tell_inner(
        &self,
        lane: Option<&mut Lane>,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        report: Report,
        require_open: bool,
    ) -> Result<Option<bool>> {
        let wrote = {
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
            if require_open && !journal.queue().asks().contains(ask) {
                return Ok(None);
            }
            if let Some(lane) = lane {
                lane.note_stale(&ask.request, ask.pr, report.stale);
            }
            match journal.write_judgement(ask.pr, report.judgement).await {
                Ok(wrote) => wrote.is_some(),
                Err(e) => {
                    if lease_lost(&e) {
                        self.let_go(&ask.repo, &mut slot).await;
                    }
                    return Err(e);
                }
            }
        };
        if wrote {
            self.publish_status(ask, &report.body).await?;
        }
        Ok(Some(wrote))
    }

    /// Write `doc.lander.judgement.<repo>.<pr>` under the repository lease and, only
    /// when a new revision was written, publish `evt.lander.status`.
    pub(super) async fn tell(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        report: Report,
    ) -> Result<bool> {
        Ok(self
            .tell_inner(Some(lane), r, s, ask, report, false)
            .await?
            .unwrap_or(false))
    }

    /// Like [Self::tell], returning `Ok(None)` without writing when `ask` is no longer
    /// in the queue.
    pub(super) async fn tell_if_open(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        report: Report,
    ) -> Result<Option<bool>> {
        self.tell_inner(Some(lane), r, s, ask, report, true).await
    }

    /// Write `doc.lander.judgement.<repo>.<pr>` for a Ready head without an open ask.
    /// Never publishes `evt.lander.status`, and skips writing if an ask opened meanwhile.
    pub(super) async fn tell_ready(
        &self,
        r: &Repo,
        s: &Settings,
        repo: &str,
        pr: u64,
        judgement: Value,
    ) -> Result<bool> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        if journal.queue().asks().iter().any(|a| a.pr == pr)
            || journal.refusing().is_some_and(|a| a.pr == pr)
        {
            return Ok(false);
        }
        match journal.write_judgement(pr, judgement).await {
            Ok(wrote) => Ok(wrote.is_some()),
            Err(e) => {
                if lease_lost(&e) {
                    self.let_go(repo, &mut slot).await;
                }
                Err(e)
            }
        }
    }

    /// Write an override's judgement under the repository lease and publish its status
    /// when it changed.
    pub(super) async fn tell_override(
        &self,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        report: Report,
    ) -> Result<bool> {
        Ok(self
            .tell_inner(None, r, s, ask, report, false)
            .await?
            .unwrap_or(false))
    }

    /// Leave out a minimum tier that no longer rests on what was judged, or for which that
    /// cannot be read. What came since has the change judged again.
    pub(super) async fn confirm_minimum(&self, judged: &mut Judged) {
        let Some(minimum) = &judged.standing.minimum else {
            return;
        };
        let stands = async {
            let view = judged.onward.as_mut().context("no view of the change")?;
            let tail = self.newest().await?;
            minimum.stands(self.hub.as_ref(), view, tail).await
        };
        if !matches!(stands.await, Ok(true)) {
            judged.standing.minimum = None;
        }
    }

    /// A later train member is compared with the merge before it, whether it joins or not.
    /// Take its minimum tier from a judgement on published `main`, and nothing else: the
    /// train goes on with the one on its prefix. Without an answer there is no minimum.
    pub(super) async fn minimum_on_main(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
        judged: &mut Judged,
        survey: &crate::journal::Survey,
    ) {
        let prefix = lane.train.replace(train::Train::default());
        let alone = self.previewed(lane, s, ask, None, survey).await;
        lane.train = prefix;
        (judged.standing.minimum, judged.onward) = match alone {
            Ok((_, _, alone)) if !lane.unread && alone.main == judged.main => {
                (alone.standing.minimum, alone.onward)
            }
            _ => (None, None),
        };
    }

    /// The status, with a minimum tier only where it still stands.
    #[inline(never)]
    pub(super) fn status_now<'f>(
        &'f self,
        ask: &'f LandAsk,
        judged: &'f mut Judged,
        place: (usize, usize),
    ) -> futures::future::BoxFuture<'f, Result<Report>> {
        Box::pin(self.build_status(ask, judged, place))
    }

    async fn build_status(
        &self,
        ask: &LandAsk,
        judged: &mut Judged,
        place: (usize, usize),
    ) -> Result<Report> {
        self.confirm_minimum(judged).await;
        judged.status(ask, place)
    }

    /// Each ask waits for the same reason, before any of it is judged. Line 1 has
    /// the command past that, so line 8 names no other.
    pub(super) async fn tell_all(
        &self,
        journal: &Journal,
        stale: &mut BTreeMap<String, Stale>,
        words: &BTreeMap<String, String>,
        batch: Batch,
        asks: &[(LandAsk, (usize, usize))],
        why: &anyhow::Error,
    ) -> Result<()> {
        for (ask, place) in asks {
            let mut judged = Judged {
                batch: Some(batch),
                ..Judged::default()
            };
            judged.standing.gone = true;
            judged.standing.word = words.get(&ask.request).cloned();
            let report = judged.unproven(ask, *place, &format!("{why:#}"))?;
            note_stale(stale, &ask.request, ask.pr, report.stale.clone());
            self.publish_with(journal, ask, &report).await?;
        }
        Ok(())
    }

    pub(super) async fn refuse(
        &self,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        body: Value,
    ) -> Result<bool> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
        if !journal.queue().asks().contains(ask) {
            return Ok(false);
        }
        if let Err(e) = journal.refuse(ask, body).await {
            self.let_go(&ask.repo, &mut slot).await;
            return Err(e);
        }
        Ok(true)
    }

    /// Say why the attempt did not land. The ask waits, and the next attempt needs a proof
    /// of its own. `proven`: this one had its proof, and its first check held.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn missed(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        judged: &mut Judged,
        place: (usize, usize),
        e: anyhow::Error,
        proven: bool,
    ) -> Result<Next> {
        lane.stuck = e.downcast_ref::<Stuck>().map(Stuck::to_string);
        let why = match e.downcast_ref::<Unmet>() {
            Some(unmet) if !proven && unmet.is_on(1) => {
                lane.unproven.insert(ask.request.clone(), unmet.to_string());
                unmet.to_string()
            }
            unmet => {
                lane.unproven.remove(&ask.request);
                match unmet {
                    // The next look shows it on its own line.
                    Some(_) => UNPROVEN.into(),
                    // Its command has to stay whole.
                    None => match &lane.stuck {
                        Some(stuck) => stuck.clone(),
                        None => format!("the last attempt did not land: {e:#}"),
                    },
                }
            }
        };
        // What the forge showed for this attempt alone, such as a hold.
        if let Some(unmet) = e.downcast_ref::<Unmet>().filter(|u| u.is_on(7)) {
            judged.standing.replace(7, unmet.clone().into());
        }
        judged.standing.gone |= lane.stuck.is_some();
        Box::pin(self.confirm_minimum(judged)).await;
        let report = judged.unproven(ask, place, &why)?;
        self.tell(lane, r, s, ask, report).await?;
        Err(e)
    }
}

/// How long a trouble is shown at most: the name of an ask and a line with its command
/// have room.
pub(super) const TROUBLE: usize = 2 * LINE;

/// `why`, masked before it is cut, as half a secret has no shape.
pub(super) fn cut(why: &str, room: usize) -> String {
    let why = redact(why);
    if why.chars().count() <= room {
        return why;
    }
    if room <= 3 {
        return why.chars().take(room).collect();
    }
    let kept: String = why.chars().take(room - 3).collect();
    kept + "..."
}

/// Two troubles of one repository, each with its own room, so that neither hides the other.
pub(super) fn beside(why: &str, merge: &str) -> String {
    format!("{}; {}", cut(why, TROUBLE), cut(merge, TROUBLE))
}

/// The health check `landing`, with the trouble of each repository. `; ` can stand
/// within one, so ` | ` is between them.
pub(super) fn deferred(trouble: &BTreeMap<String, String>) -> Check {
    if trouble.is_empty() {
        return Check::ok("landing", "no landing deferred by an error");
    }
    let room = 2 * TROUBLE + 2;
    let each = trouble.iter();
    let each = each.map(|(repo, why)| format!("{repo}: {}", cut(why, room).replace(" | ", "; ")));
    let all = each.collect::<Vec<_>>().join(" | ");
    Check::warn("landing", all, "see hgl-ai land pending")
}

/// The health check `documents`: the own documents that this run could not read.
pub(super) fn rebuilt(lines: &[String]) -> Check {
    if lines.is_empty() {
        return Check::ok("documents", "no saved document had to be rebuilt");
    }
    Check::warn(
        "documents",
        redact(&lines.join(" | ")),
        "nothing: the lander goes on by itself. A change whose evidence no longer counts needs \
         it again, or merge",
    )
}

fn note_stale(stale: &mut BTreeMap<String, Stale>, id: &str, pr: u64, why: Option<String>) {
    let Some(why) = why else {
        stale.remove(id);
        return;
    };
    if let Some(row) = stale.get(id)
        && row.pr == pr
        && row.why == why
    {
        return;
    }
    stale.insert(
        id.into(),
        Stale {
            pr,
            why,
            since: None,
        },
    );
}

impl Lane {
    /// This trouble with the stop of compiling ahead beside it, which hides none.
    pub(super) fn with_stop(&self, why: Option<String>) -> Option<String> {
        match (why, self.ahead_stop.clone()) {
            (Some(why), Some(stop)) => Some(beside(&why, &stop)),
            (why, stop) => why.or(stop),
        }
    }

    pub(super) fn note_stale(&mut self, id: &str, pr: u64, why: Option<String>) {
        note_stale(&mut self.stale, id, pr, why);
    }

    /// A rejected request, stale receipt or tier shortfall needs a change.
    /// Ordinary waits for a turn, gate or train have no deadline here.
    pub(super) fn stale_evidence(&mut self, now: Time, limit: u32) -> BTreeMap<String, String> {
        let mut alarms = BTreeMap::new();
        if !self.served {
            // The other lander now owns the queue. Rejudge from scratch
            // if this loop ever takes it back.
            self.stale.clear();
            return alarms;
        }
        for row in self.stale.values_mut() {
            let since = *row.since.get_or_insert(now);
            if now - since >= seconds(limit) {
                let key = format!("{}#{}", self.repo, row.pr);
                alarms.insert(key, format!("not_ready for at least {limit}s: {}", row.why));
            }
        }
        alarms
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::forward::forward_hub;
    use super::*;
    use hgl_ai_kit::hub::{
        Result as HubResult, SendReceipt,
        memory::{MemoryClient, MemoryHub},
    };

    fn serving() -> Lane {
        let mut lane = Lane::new("demo".into());
        lane.served = true;
        lane
    }

    fn report(pr: u64, item: usize, why: anyhow::Error) -> Report {
        let ask = LandAsk {
            repo: "demo".into(),
            pr,
            issue: None,
            head: "a".repeat(40),
            asked_at: Time::UNIX_EPOCH,
            request: format!("ask-{pr}"),
            revision: 1,
            under_way: false,
        };
        let mut standing = Standing::default();
        standing.take::<()>(item, Err(why));
        let judgement = standing.judgement_at(&ask.head, 0, None);
        let doc = judgement.document(
            &ask.repo,
            ask.pr,
            ask.issue,
            Some(crate::judgement::Ask {
                request: &ask.request,
                place: 1,
                of: 1,
            }),
            1,
        );
        let body = standing.status(&ask, None, &[], (1, 1));
        Report::new(doc, body, &standing)
    }

    fn stale(pr: u64, seq: u64) -> Report {
        report(pr, 2, on(2, crate::evidence::earlier(seq)))
    }

    fn at(s: i64) -> Time {
        Time::from_timestamp(s, 0).unwrap()
    }

    #[test]
    fn stale_evidence_warns_only_while_the_same_reason_persists() {
        let mut lane = serving();
        lane.note_stale("ask", 12, stale(12, 17).stale);
        assert!(lane.stale_evidence(at(0), 30).is_empty());
        assert!(lane.stale_evidence(at(29), 30).is_empty());
        let warnings = lane.stale_evidence(at(30), 30);
        assert!(warnings["demo#12"].contains("EVT 17"));
        lane.note_stale("ask", 12, stale(12, 22).stale);
        assert!(lane.stale_evidence(at(31), 30).is_empty());
        lane.note_stale(
            "ask",
            12,
            report(12, 1, on(1, "waiting for the turn")).stale,
        );
        assert!(lane.stale_evidence(at(100), 30).is_empty());
        lane.note_stale("ask", 12, stale(12, 17).stale);
        assert!(lane.stale_evidence(at(200), 30).is_empty());
        lane.stale.clear();
        assert!(lane.stale_evidence(at(300), 30).is_empty());
        assert!(lane.stale.is_empty());
    }

    #[test]
    fn a_tier_shortfall_uses_the_current_limit_until_the_label_is_raised() {
        let mut lane = serving();
        let gap = |actual| {
            let error = crate::tier::Shortfall {
                minimum: 3,
                actual,
                causes: vec!["tier-3 on task #7, until it is removed".into()],
            };
            report(12, 1, error.into())
        };
        lane.note_stale("ask", 12, gap(Some(2)).stale);
        assert!(lane.stale_evidence(at(0), 30).is_empty());
        assert!(lane.stale_evidence(at(29), 30).is_empty());
        let warnings = lane.stale_evidence(at(31), 30);
        assert_eq!(
            warnings["demo#12"],
            "not_ready for at least 30s: PR tier 2 below minimum 3: add tier-3 to the PR, \
             or clear each cause: tier-3 on task #7, until it is removed"
        );
        assert!(lane.stale_evidence(at(32), 60).is_empty());
        assert!(lane.stale_evidence(at(60), 60).contains_key("demo#12"));

        lane.note_stale("ask", 12, gap(None).stale);
        assert!(lane.stale_evidence(at(61), 30).is_empty());
        assert!(lane.stale_evidence(at(70), 30).is_empty());
        let warnings = lane.stale_evidence(at(71), 10);
        assert!(warnings["demo#12"].contains("missing PR tier (minimum 3)"));

        lane.note_stale("ask", 12, gap(Some(2)).stale);
        assert!(lane.stale_evidence(at(72), 30).is_empty());
        // The raised label passes the tier check. Only the build is pending.
        lane.note_stale(
            "ask",
            12,
            report(12, 5, on(5, "waiting for the gate")).stale,
        );
        assert!(lane.stale_evidence(at(80), 30).is_empty());
        assert!(lane.stale_evidence(at(110), 30).is_empty());
        assert!(lane.stale.is_empty());
    }

    #[test]
    fn a_replacement_build_can_cite_an_old_build_without_warning() {
        let mut lane = serving();
        let more = format!(" ({})", crate::evidence::earlier(17));
        let why = Judged::default()
            .note(
                ("unit", "platform"),
                "platform",
                State::Building("replacement".into()),
                &more,
            )
            .unwrap();
        assert!(why.contains("build replacement asked") && why.contains("present visit"));
        lane.note_stale("ask", 12, report(12, 5, on(5, why)).stale);
        assert!(lane.stale_evidence(at(0), 30).is_empty());
        assert!(lane.stale_evidence(at(60), 30).is_empty());
    }

    #[test]
    fn every_overdue_pr_is_visible_until_the_lane_is_followed() {
        let mut lane = serving();
        let rejected = crate::contract_read::Rejected("designer failure".into());
        lane.note_stale("a", 12, report(12, 1, anyhow::Error::msg(rejected)).stale);
        lane.note_stale("b", 13, stale(13, 22).stale);
        assert!(lane.stale_evidence(at(0), 30).is_empty());
        let alarms = lane.stale_evidence(at(30), 30);
        let health = deferred(&alarms);
        assert!(health.detail.contains("demo#12") && health.detail.contains("designer failure"));
        assert!(health.detail.contains("demo#13") && health.detail.contains("EVT 22"));
        lane.served = false;
        assert!(lane.stale_evidence(at(31), 30).is_empty());
        assert!(lane.stale.is_empty());
        lane.served = true;
        assert!(lane.stale_evidence(at(61), 30).is_empty());
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Order {
        Doc(u64, u64),
        Event(String),
    }

    /// Observe the exact order of successful document writes and status event publishes.
    struct Trace(MemoryClient, Arc<std::sync::Mutex<Vec<Order>>>);

    forward_hub! {
        writes Trace,
        async fn publish(&self, event: Draft) -> HubResult<SendReceipt> {
            let kind = event.kind.clone();
            let outcome = event.body["outcome"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let receipt = self.0.publish(event).await?;
            if kind == "evt.lander.status" {
                self.1.lock().unwrap().push(Order::Event(outcome));
            }
            Ok(receipt)
        }
        async fn doc_create(&self, name: &str, value: Value) -> HubResult<Revision> {
            let serial = value["serial"].as_u64().unwrap_or_default();
            let through = value["judged"]["through"].as_u64().unwrap_or_default();
            let rev = self.0.doc_create(name, value).await?;
            if name == "doc.lander.judgement.demo.40" {
                self.1.lock().unwrap().push(Order::Doc(serial, through));
            }
            Ok(rev)
        }
        async fn doc_update(&self, name: &str, value: Value, at: Revision) -> HubResult<Revision> {
            let serial = value["serial"].as_u64().unwrap_or_default();
            let through = value["judged"]["through"].as_u64().unwrap_or_default();
            let rev = self.0.doc_update(name, value, at).await?;
            if name == "doc.lander.judgement.demo.40" {
                self.1.lock().unwrap().push(Order::Doc(serial, through));
            }
            Ok(rev)
        }
    }

    fn make_report(ask: &LandAsk, through: u64, note: Option<&str>) -> Result<Report> {
        let mut judged = Judged {
            batch: Some(Batch::Host(16)),
            through,
            main: Some("c".repeat(40)),
            ..Judged::default()
        };
        judged.standing.rules = Some(17);
        judged.standing.settings = Some("[github.gate.demo]\n".into());
        for item in 1..=7 {
            judged.standing.take(item, Ok(()));
        }
        if let Some(why) = note {
            judged.standing.replace(2, on(2, why));
        }
        judged.status(ask, (1, 1))
    }

    async fn open_lander(
        memory: &MemoryHub,
        log: Arc<std::sync::Mutex<Vec<Order>>>,
        settings_path: &std::path::Path,
    ) -> Result<Arc<Lander>> {
        let hub: Arc<dyn Hub> = Arc::new(Trace(memory.connect("lander"), log));
        Lander::open(hub, Box::new(Hosts), Live::open(settings_path)?).await
    }

    #[tokio::test(start_paused = true)]
    async fn cut_after_every_write_keeps_one_revision_per_change_and_doc_before_event() -> Result<()>
    {
        const DOC: &str = "doc.lander.judgement.demo.40";
        const STATUS: &str = "evt.lander.status";

        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "[lander]\nlanding='landing.toml'\nfull_name='Acme/{repo}'\n\
             hub={url='nats://hub',credential='seed'}\n\
             forge={url='https://forge/{repo}.git'}\nmirror={url='https://second/{repo}.git'}\n",
        )?;
        let ask = LandAsk {
            repo: "demo".into(),
            pr: 40,
            issue: Some(12),
            head: "a".repeat(40),
            asked_at: Time::UNIX_EPOCH,
            request: "land-40-1".into(),
            revision: 1,
            under_way: false,
        };
        // Three distinct changes: waiting at EVT 10, new fact at EVT 11 (same lines/answer),
        // and ready to land at EVT 12.
        let changes = [
            (10_u64, Some("waiting for review")),
            (11_u64, Some("waiting for review")),
            (12_u64, None),
        ];

        // Baseline without cuts, then cut every write of DOC and STATUS, both retrying
        // on the same lander and restarting on a fresh lander.
        let mut cases: Vec<(Option<(&str, usize)>, bool)> = vec![(None, false)];
        for point in [DOC, STATUS] {
            for after in 0..changes.len() {
                cases.push((Some((point, after)), false));
                cases.push((Some((point, after)), true));
            }
        }

        for (cut, restart) in cases {
            let (memory, _) = MemoryHub::scripted();
            let log = Arc::new(std::sync::Mutex::new(Vec::<Order>::new()));
            let mut lander = open_lander(&memory, log.clone(), file.path()).await?;
            let s = lander.settings.current();
            let mut lane = Lane::new("demo".into());
            let mut r = lander.repo("demo");
            drop(lander.free_slot(&r, "demo", &s.figures).await?);

            if let Some((point, after)) = cut {
                memory.cut(point, after);
            }

            let mut saw_cut = false;
            for (through, note) in changes {
                let report = make_report(&ask, through, note)?;
                match lander.tell(&mut lane, &r, &s, &ask, report.clone()).await {
                    Ok(_) => {}
                    Err(e) => {
                        assert!(cut.is_some(), "unexpected error without cut: {e:#}");
                        saw_cut = true;
                        // At the exact point of failure, no event may precede its document.
                        let ops = log.lock().unwrap().clone();
                        let docs = ops.iter().filter(|o| matches!(o, Order::Doc(..))).count();
                        let events = ops.iter().filter(|o| matches!(o, Order::Event(_))).count();
                        assert!(
                            events <= docs,
                            "event published before document at {cut:?}: {ops:?}"
                        );
                        if restart {
                            lander.give_back().await;
                            lander = open_lander(&memory, log.clone(), file.path()).await?;
                            lane = Lane::new("demo".into());
                            r = lander.repo("demo");
                        }
                        // Retry (or fresh lander) must succeed without duplicating the revision.
                        lander.tell(&mut lane, &r, &s, &ask, report.clone()).await?;
                    }
                }
                // Repeating the exact same judgement (and after a restart) writes nothing.
                assert!(!lander.tell(&mut lane, &r, &s, &ask, report).await?);
            }
            if cut.is_some() {
                assert!(saw_cut, "cut {cut:?} was never hit");
            }

            // One revision per change, serials 1..=3, all schema-valid.
            let writes: Vec<_> = memory
                .writes()
                .into_iter()
                .filter(|w| w.name == DOC)
                .collect();
            let serials: Vec<_> = writes
                .iter()
                .map(|w| w.value["serial"].as_u64().unwrap())
                .collect();
            assert_eq!(
                serials,
                [1, 2, 3],
                "expected one revision per change at {cut:?} restart={restart}"
            );
            for w in &writes {
                assert!(
                    schema::accepts("doc.lander.judgement.v1", &w.value),
                    "invalid judgement doc: {}",
                    w.value
                );
            }

            // Every event in the log immediately follows its document write, never before.
            let ops = log.lock().unwrap().clone();
            let mut seen_docs = 0usize;
            let mut seen_events = 0usize;
            let mut last_was_doc = false;
            for op in &ops {
                match op {
                    Order::Doc(_, _) => {
                        seen_docs += 1;
                        last_was_doc = true;
                    }
                    Order::Event(_) => {
                        assert!(
                            last_was_doc,
                            "event appeared without preceding doc write at {cut:?}: {ops:?}"
                        );
                        seen_events += 1;
                        assert!(seen_events <= seen_docs);
                        last_was_doc = false;
                    }
                }
            }
            assert_eq!(seen_docs, 3, "{cut:?}: {ops:?}");
            assert_eq!(seen_events, 3, "{cut:?}: {ops:?}");

            // After a restart, repeating the already-published judgement neither writes
            // a new revision nor publishes another status.
            lander.give_back().await;
            let fresh = open_lander(&memory, log.clone(), file.path()).await?;
            let s_fresh = fresh.settings.current();
            let mut lane_fresh = Lane::new("demo".into());
            let r_fresh = fresh.repo("demo");
            let last = make_report(&ask, changes[2].0, changes[2].1)?;
            assert!(
                !fresh
                    .tell(&mut lane_fresh, &r_fresh, &s_fresh, &ask, last)
                    .await?
            );
            assert_eq!(log.lock().unwrap().len(), ops.len(), "{cut:?}: {ops:?}");
            fresh.give_back().await;
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn unpublished_status_is_retried_without_rewriting_judgement_and_across_restart()
    -> Result<()> {
        const DOC: &str = "doc.lander.judgement.demo.40";
        const STATUS: &str = "evt.lander.status";

        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "[lander]\nlanding='landing.toml'\nfull_name='Acme/{repo}'\n\
             hub={url='nats://hub',credential='seed'}\n\
             forge={url='https://forge/{repo}.git'}\nmirror={url='https://second/{repo}.git'}\n",
        )?;
        let ask = LandAsk {
            repo: "demo".into(),
            pr: 40,
            issue: Some(12),
            head: "a".repeat(40),
            asked_at: Time::UNIX_EPOCH,
            request: "land-40-1".into(),
            revision: 1,
            under_way: false,
        };
        let report = make_report(&ask, 10, Some("waiting for review"))?;

        for restart in [false, true] {
            let (memory, _) = MemoryHub::scripted();
            let log = Arc::new(std::sync::Mutex::new(Vec::<Order>::new()));
            let mut lander = open_lander(&memory, log.clone(), file.path()).await?;
            let mut s = lander.settings.current();
            let mut lane = Lane::new("demo".into());
            let mut r = lander.repo("demo");
            drop(lander.free_slot(&r, "demo", &s.figures).await?);

            memory.cut(STATUS, 0);
            assert!(
                lander
                    .tell(&mut lane, &r, &s, &ask, report.clone())
                    .await
                    .is_err()
            );
            assert_eq!(log.lock().unwrap().as_slice(), [Order::Doc(1, 10)]);

            if restart {
                lander.give_back().await;
                lander = open_lander(&memory, log.clone(), file.path()).await?;
                s = lander.settings.current();
                lane = Lane::new("demo".into());
                r = lander.repo("demo");
            }

            // Next round makes the lost status good without rewriting the judgement doc.
            assert!(lander.tell(&mut lane, &r, &s, &ask, report.clone()).await?);
            assert_eq!(
                log.lock().unwrap().as_slice(),
                [Order::Doc(1, 10), Order::Event("not_ready".into())],
                "restart={restart}"
            );
            assert_eq!(
                memory.writes().iter().filter(|w| w.name == DOC).count(),
                1,
                "restart={restart}"
            );

            // Once published, neither the next round nor a restart repeats the status.
            assert!(!lander.tell(&mut lane, &r, &s, &ask, report.clone()).await?);
            lander.give_back().await;
            let fresh = open_lander(&memory, log.clone(), file.path()).await?;
            let s_fresh = fresh.settings.current();
            let mut lane_fresh = Lane::new("demo".into());
            let r_fresh = fresh.repo("demo");
            assert!(
                !fresh
                    .tell(&mut lane_fresh, &r_fresh, &s_fresh, &ask, report.clone())
                    .await?
            );
            assert_eq!(
                log.lock().unwrap().as_slice(),
                [Order::Doc(1, 10), Order::Event("not_ready".into())],
                "restart={restart}"
            );
            fresh.give_back().await;
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn publish_with_retries_unpublished_status_and_does_not_repeat_published() -> Result<()> {
        const DOC: &str = "doc.lander.judgement.demo.40";
        const STATUS: &str = "evt.lander.status";

        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "[lander]\nlanding='landing.toml'\nfull_name='Acme/{repo}'\n\
             hub={url='nats://hub',credential='seed'}\n\
             forge={url='https://forge/{repo}.git'}\nmirror={url='https://second/{repo}.git'}\n",
        )?;
        let ask = LandAsk {
            repo: "demo".into(),
            pr: 40,
            issue: Some(12),
            head: "a".repeat(40),
            asked_at: Time::UNIX_EPOCH,
            request: "land-40-1".into(),
            revision: 1,
            under_way: false,
        };
        let report = make_report(&ask, 10, Some("waiting for review"))?;

        for restart in [false, true] {
            let (memory, _) = MemoryHub::scripted();
            let log = Arc::new(std::sync::Mutex::new(Vec::<Order>::new()));
            let mut lander = open_lander(&memory, log.clone(), file.path()).await?;
            let mut s = lander.settings.current();
            let mut r = lander.repo("demo");
            drop(lander.free_slot(&r, "demo", &s.figures).await?);

            memory.cut(STATUS, 0);
            {
                let mut slot = r.slot.lock().await;
                let journal = lander.journal(&mut slot, "demo", &s.figures).await?;
                assert!(lander.publish_with(journal, &ask, &report).await.is_err());
            }
            assert_eq!(log.lock().unwrap().as_slice(), [Order::Doc(1, 10)]);

            if restart {
                lander.give_back().await;
                lander = open_lander(&memory, log.clone(), file.path()).await?;
                s = lander.settings.current();
                r = lander.repo("demo");
            }

            {
                let mut slot = r.slot.lock().await;
                let journal = lander.journal(&mut slot, "demo", &s.figures).await?;
                assert!(lander.publish_with(journal, &ask, &report).await?);
                assert!(!lander.publish_with(journal, &ask, &report).await?);
            }
            assert_eq!(
                log.lock().unwrap().as_slice(),
                [Order::Doc(1, 10), Order::Event("not_ready".into())],
                "restart={restart}"
            );
            assert_eq!(
                memory.writes().iter().filter(|w| w.name == DOC).count(),
                1,
                "restart={restart}"
            );

            lander.give_back().await;
            let fresh = open_lander(&memory, log.clone(), file.path()).await?;
            let s_fresh = fresh.settings.current();
            let r_fresh = fresh.repo("demo");
            {
                let mut slot = r_fresh.slot.lock().await;
                let journal = fresh.journal(&mut slot, "demo", &s_fresh.figures).await?;
                assert!(!fresh.publish_with(journal, &ask, &report).await?);
            }
            assert_eq!(
                log.lock().unwrap().as_slice(),
                [Order::Doc(1, 10), Order::Event("not_ready".into())],
                "restart={restart}"
            );
            fresh.give_back().await;
        }
        Ok(())
    }
}
