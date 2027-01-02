use super::*;

/// Keep the judgement beside the public status. Only the body goes to EVT.
#[derive(Clone, PartialEq)]
pub(super) struct Report {
    body: Value,
    stale: Option<String>,
}

impl Report {
    #[cfg(all(test, unix))]
    pub(super) fn body(&self) -> &Value {
        &self.body
    }

    pub(super) fn new(body: Value, standing: &Standing) -> Self {
        let stale = if body["outcome"] == "not_ready" {
            standing.stale_evidence().map(str::to_owned)
        } else {
            None
        };
        Self { body, stale }
    }
}

impl Lander {
    pub(super) async fn tell(&self, ask: &LandAsk, report: &Report) -> Result<()> {
        let event = Draft::new("evt.lander.status", report.body.clone())
            .id(format!("status-{}", hub::new_id()))
            .about(ask.about());
        let place = self.hub.publish(event).await?.place.seq;
        self.same_evt().await?;
        self.tail.fetch_max(place, Ordering::Relaxed);
        Ok(())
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
        told: &mut BTreeMap<String, Report>,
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
            let body = judged.unproven(ask, *place, &format!("{why:#}"))?;
            if told.get(&ask.request) != Some(&body) {
                self.tell(ask, &body).await?;
                told.insert(ask.request.clone(), body);
            }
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
    pub(super) async fn missed(
        &self,
        lane: &mut Lane,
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
        let body = judged.unproven(ask, place, &why)?;
        if lane.told.get(&ask.request) != Some(&body) {
            self.tell(ask, &body).await?;
            lane.told.insert(ask.request.clone(), body);
        }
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

impl Lane {
    /// This trouble with the stop of compiling ahead beside it, which hides none.
    pub(super) fn with_stop(&self, why: Option<String>) -> Option<String> {
        match (why, self.ahead_stop.clone()) {
            (Some(why), Some(stop)) => Some(beside(&why, &stop)),
            (why, stop) => why.or(stop),
        }
    }

    /// A rejected request, stale receipt or tier shortfall needs a change.
    /// Ordinary waits for a turn, gate or train have no deadline here.
    pub(super) fn stale_evidence(&mut self, now: Time, limit: u32) -> BTreeMap<String, String> {
        let mut alarms = BTreeMap::new();
        if !self.served {
            // The other lander now owns the queue. Rejudge from scratch
            // if this loop ever takes it back.
            self.told.clear();
            self.stale.clear();
            return alarms;
        }
        self.stale.retain(|id, _| self.told.contains_key(id));
        for (id, report) in &self.told {
            let Some(why) = &report.stale else {
                self.stale.remove(id);
                continue;
            };
            let row = self
                .stale
                .entry(id.clone())
                .or_insert_with(|| (why.clone(), now));
            if &row.0 != why {
                *row = (why.clone(), now);
            }
            if now - row.1 >= seconds(limit) {
                let key = format!("{}#{}", self.repo, report.body["pr"]);
                alarms.insert(key, format!("not_ready for at least {limit}s: {why}"));
            }
        }
        alarms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        Report::new(standing.status(&ask, None, &[], (1, 1)), &standing)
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
        lane.told.insert("ask".into(), stale(12, 17));
        assert!(lane.stale_evidence(at(0), 30).is_empty());
        assert!(lane.stale_evidence(at(29), 30).is_empty());
        let warnings = lane.stale_evidence(at(30), 30);
        assert!(warnings["demo#12"].contains("EVT 17"));
        lane.told.insert("ask".into(), stale(12, 22));
        assert!(lane.stale_evidence(at(31), 30).is_empty());
        lane.told
            .insert("ask".into(), report(12, 1, on(1, "waiting for the turn")));
        assert!(lane.stale_evidence(at(100), 30).is_empty());
        lane.told.insert("ask".into(), stale(12, 17));
        assert!(lane.stale_evidence(at(200), 30).is_empty());
        lane.told.clear();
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
        lane.told.insert("ask".into(), gap(Some(2)));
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

        lane.told.insert("ask".into(), gap(None));
        assert!(lane.stale_evidence(at(61), 30).is_empty());
        assert!(lane.stale_evidence(at(70), 30).is_empty());
        let warnings = lane.stale_evidence(at(71), 10);
        assert!(warnings["demo#12"].contains("missing PR tier (minimum 3)"));

        lane.told.insert("ask".into(), gap(Some(2)));
        assert!(lane.stale_evidence(at(72), 30).is_empty());
        // The raised label passes the tier check. Only the build is pending.
        lane.told
            .insert("ask".into(), report(12, 5, on(5, "waiting for the gate")));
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
        lane.told.insert("ask".into(), report(12, 5, on(5, why)));
        assert!(lane.stale_evidence(at(0), 30).is_empty());
        assert!(lane.stale_evidence(at(60), 30).is_empty());
    }

    #[test]
    fn every_overdue_pr_is_visible_until_the_lane_is_followed() {
        let mut lane = serving();
        let rejected = crate::contract_read::Rejected("designer failure".into());
        lane.told
            .insert("a".into(), report(12, 1, anyhow::Error::msg(rejected)));
        lane.told.insert("b".into(), stale(13, 22));
        assert!(lane.stale_evidence(at(0), 30).is_empty());
        let alarms = lane.stale_evidence(at(30), 30);
        let health = deferred(&alarms);
        assert!(health.detail.contains("demo#12") && health.detail.contains("designer failure"));
        assert!(health.detail.contains("demo#13") && health.detail.contains("EVT 22"));
        lane.served = false;
        assert!(lane.stale_evidence(at(31), 30).is_empty());
        assert!(lane.told.is_empty() && lane.stale.is_empty());
        lane.served = true;
        assert!(lane.stale_evidence(at(61), 30).is_empty());
    }
}
