use super::*;

impl Lander {
    pub(super) async fn tell(&self, ask: &LandAsk, body: &Value) -> Result<()> {
        let event = Draft::new("evt.lander.status", body.clone())
            .id(format!("status-{}", hub::new_id()))
            .about(ask.about());
        let place = self.hub.publish(event).await?.place.seq;
        self.same_evt().await?;
        self.tail.fetch_max(place, Ordering::Relaxed);
        Ok(())
    }

    /// Each ask waits for the same reason, before any of it is judged. Line 1 has
    /// the command past that, so line 8 names no other.
    pub(super) async fn tell_all(
        &self,
        told: &mut BTreeMap<String, Value>,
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
    /// A repeat of the same evidence cannot cure a rejected request or
    /// receipt. Ordinary waits for a turn, gate or train have no deadline here.
    pub(super) fn stale_evidence(&mut self, now: Time, limit: u32) -> Option<String> {
        self.stale.retain(|id, _| self.told.contains_key(id));
        let mut alarm = None;
        for (id, body) in &self.told {
            let reason = body["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|line| line["status"] == "missing")
                .filter_map(|line| line["record"].as_str())
                .find(|why| {
                    why.contains("present visit")
                        || why.contains("this visit is proved only")
                        || why.contains("not asked for after the designer's read")
                        || why.contains("hub storage time unavailable")
                        || why.contains("the rules name no single designer")
                        || why.contains("the designer by the rules of now")
                });
            let ("not_ready", Some(why)) = (body["outcome"].as_str().unwrap_or_default(), reason)
            else {
                self.stale.remove(id);
                continue;
            };
            let row = self
                .stale
                .entry(id.clone())
                .or_insert_with(|| (why.into(), now));
            if row.0 != why {
                *row = (why.into(), now);
            }
            if now - row.1 >= seconds(limit) {
                alarm.get_or_insert_with(|| {
                    format!(
                        "{}#{} not_ready for at least {limit}s: {why}",
                        self.repo, body["pr"]
                    )
                });
            }
        }
        alarm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_evidence_warns_only_while_the_same_reason_persists() {
        let mut lane = Lane::new("demo".into());
        let at = |s| Time::from_timestamp(s, 0).unwrap();
        let status = |reason: &str| {
            json!({"pr":12,"outcome":"not_ready",
            "lines":[{"status":"missing","record":reason}]})
        };
        let stale = status(&crate::evidence::earlier(17));
        lane.told.insert("ask".into(), stale.clone());
        assert_eq!(lane.stale_evidence(at(0), 30), None);
        assert_eq!(lane.stale_evidence(at(29), 30), None);
        let warning = lane.stale_evidence(at(30), 30).unwrap();
        assert!(warning.contains("demo#12") && warning.contains("EVT 17"));
        lane.told
            .insert("ask".into(), status(&crate::evidence::earlier(22)));
        assert_eq!(lane.stale_evidence(at(31), 30), None);
        lane.told.insert("ask".into(), status("waiting for gate"));
        assert_eq!(lane.stale_evidence(at(100), 30), None);
        lane.told.insert("ask".into(), stale);
        assert_eq!(lane.stale_evidence(at(200), 30), None);
        lane.told.clear();
        assert_eq!(lane.stale_evidence(at(300), 30), None);
        assert!(lane.stale.is_empty());
    }
}
