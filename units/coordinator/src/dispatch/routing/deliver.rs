use super::*;

impl Handling<'_> {
    /// Retire an order that another takes the place of. If its bind was
    /// written, the reviewer is bound: put that on record. A send-back whose
    /// bind won is not replaced but finished, which records it.
    pub(super) async fn supplant(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        order: &Order,
    ) -> Result<Evidence> {
        let evidence = self.retire(hub, j, order).await?;
        if evidence == Evidence::Written
            && order.step().is_some()
            && order.intent.action != "sendback"
        {
            let decision = order.decision(&j.row.task);
            if self.kept.on_record(hub, &decision).await?.is_none() {
                self.kept.publish(hub, decision).await?;
            }
        }
        Ok(evidence)
    }

    pub(super) async fn retire(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        order: &Order,
    ) -> Result<Evidence> {
        let Some(step) = order.step() else {
            return Ok(Evidence::Written);
        };
        let step = step.of_life(j.row.life());
        let b = step.binding;
        if self.kept.has_record(hub, &order.id).await? {
            return Ok(Evidence::Written);
        }
        let mut evidence = reconcile((hub, &self.reading), &step, "", &mut None).await?;
        if evidence == Evidence::Unknown {
            let until = hub.clock().now() + chrono::Duration::seconds(self.bind_seconds().into());
            let answer = self.reading.ask(hub, step.void(), until).await?;
            evidence = reconcile((hub, &self.reading), &step, "", &mut None).await?;
            if evidence == Evidence::Unknown && matches!(answer, Answer::NoAnswer { .. }) {
                return Err(Unanswered::of(&step).into());
            }
        }
        ensure!(
            evidence != Evidence::Unknown,
            "waiting for obsolete bind or void"
        );
        if evidence == Evidence::Voided {
            j.reservations
                .retain(|(w, held)| w != step.worker || held != b);
        }
        Ok(evidence)
    }

    /// Whether a review that needs an effort still has its reviewer at it. A
    /// bind that was written once can have been followed by another.
    pub(super) async fn holds_effort(
        &self,
        hub: &dyn Hub,
        proofs: &Proofs,
        order: &Order,
    ) -> Result<bool> {
        let intent = &order.intent;
        let Some((w, b)) = intent
            .reviewer
            .as_ref()
            .filter(|_| intent.action == "review")
        else {
            return Ok(true);
        };
        let needs = match intent.needs_effort {
            Some(needs) => needs,
            // Its stage is not on record. Any that its reviewer could have by the
            // rules that it was picked by counts, and so do rules that are gone.
            None => {
                let doc = PolicyDoc::read_at(hub, order.revision)
                    .await
                    .map_err(anyhow::Error::msg)?;
                let rows = doc.as_ref().and_then(|d| d.rows().ok());
                rows.is_none_or(|p| p.role_needs_effort(&w.role))
            }
        };
        if !needs {
            return Ok(true);
        }
        let mut now = Snapshot::default();
        if let Some(unread) = unread_worker(hub, w).await? {
            return Err(unread.into());
        }
        if let Some(doc) = hub.doc_get(&closing::doc_key(&w.seat())?).await? {
            if !closing::is_of(&doc.value, w) {
                // A pick goes by its bindings all the same, and would choose this
                // one again. The task waits until the document is put right.
                let seat = w.seat().written();
                let why = format!("the document of {seat} names another task");
                return Err(Unreadable(why).into());
            }
            now.seat(doc.value)?;
        }
        let holds = proofs.holds(w, b, &now);
        if !holds {
            // The next pick has to see what is bound now.
            self.reading.end();
        }
        Ok(holds)
    }

    pub(super) async fn deliver(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        order: &Order,
        rev: &mut Revision,
        (rules, step): (Revision, &inputs::Step),
        retry: bool,
    ) -> Result<Delivery> {
        let decision = order.decision(&j.row.task);
        let task = j.row.task.clone();
        let check = async |rev: Revision| {
            inputs::check(hub, &self.reading, &task, rules, None, step).await?;
            ensure!(
                hub.doc_get(KEY).await?.is_some_and(|d| d.revision == rev),
                "routing inputs changed"
            );
            Ok::<_, anyhow::Error>(())
        };
        check(*rev).await?;
        // The author's worker or topic is there already. Its decision names
        // the note, so the note goes first.
        if order.told_first() {
            self.tell(hub, &j.row.task, order).await?;
            return Ok(Delivery::Sent);
        }
        if self.kept.on_record(hub, &decision).await?.is_none() {
            if let Some(step) = order.step() {
                let step = step.of_life(j.row.life());
                let b = step.binding;
                match reconcile((hub, &self.reading), &step, "", &mut None).await? {
                    Evidence::Written => (),
                    Evidence::Voided => return Ok(Delivery::Refused(String::new())),
                    Evidence::Unknown => {
                        if again::waits_for_host(hub, &j.row.task, &b.host).await? {
                            return Err(Unanswered::known(&step).into());
                        }
                        let until = hub.clock().now()
                            + chrono::Duration::seconds(self.bind_seconds().into());
                        let request = step.bind();
                        let id = request.id.clone().unwrap();
                        let answer = self.reading.ask(hub, request, until).await?;
                        let silent = matches!(answer, Answer::NoAnswer { .. });
                        let reply = match answer {
                            Answer::Reply(answer) => {
                                let (reply_id, reply) =
                                    Reply::of(&answer.body).context("bad bind reply")?;
                                ensure!(id == reply_id, "wrong bind reply");
                                Some(reply)
                            }
                            _ => None,
                        };
                        if !reply.as_ref().is_some_and(|r| r.state == State::Done) {
                            let refusal = reply.filter(|r| r.state == State::Refused);
                            let why = refusal
                                .as_ref()
                                .and_then(|r| r.reason.as_deref())
                                .unwrap_or_default();
                            let mut evidence = reconcile(
                                (hub, &self.reading),
                                &step,
                                why,
                                &mut j.row.routing.waiting,
                            )
                            .await?;
                            // Its number is gone, whatever the refusal says.
                            let why = match evidence {
                                Evidence::Voided => "",
                                _ => why,
                            };
                            if evidence == Evidence::Unknown {
                                if silent {
                                    return Err(Unanswered::of(&step).into());
                                }
                                ensure!(refusal.is_some(), "bind not complete");
                                if retry {
                                    // Save the wait before the void. The first bind can
                                    // still win, in which case delivery must continue.
                                    if j.row.routing.waiting.is_some() {
                                        *rev = j.save(hub, Some(*rev)).await?;
                                    }
                                    evidence = self.retire(hub, j, order).await?;
                                }
                            }
                            if evidence != Evidence::Written {
                                j.reservations
                                    .retain(|(w, held)| w != step.worker || held != b);
                                return Ok(Delivery::Refused(why.to_owned()));
                            }
                        } else if b.effort.is_some() {
                            // The reply does not say what was bound. Send no
                            // request before the document has this very effort.
                            let evidence =
                                reconcile((hub, &self.reading), &step, "", &mut None).await?;
                            match evidence {
                                Evidence::Written => (),
                                Evidence::Voided => return Ok(Delivery::Refused(String::new())),
                                Evidence::Unknown => bail!("the bind's effort is not acknowledged"),
                            }
                        }
                    }
                }
            }
            if order.bind {
                j.row.routing.waiting = None;
            }
            if !self.holds_effort(hub, &j.row.proofs, order).await? {
                return Ok(Delivery::Superseded);
            }
            check(*rev).await?;
            self.kept.publish(hub, decision).await?;
        }
        if let Some(to) = &order.intent.recipient {
            check(*rev).await?;
            let Some(note) = order.note(&j.row.task, self.notes.as_ref()) else {
                return Ok(Delivery::Pending);
            };
            let seq = if let Some(seq) = self.kept.on_record_to(hub, &note, Some(to)).await? {
                seq
            } else {
                // The binding can have changed since the decision went out.
                if !self.holds_effort(hub, &j.row.proofs, order).await? {
                    return Ok(Delivery::Superseded);
                }
                self.notes.send(hub, to, note).await?
            };
            if order.intent.action == "signoff" {
                j.row.proofs.requested(seq, order.cause());
            }
            if order.intent.action == "review"
                && let Some((w, b)) = &order.intent.reviewer
            {
                j.row
                    .proofs
                    .sent(seq, order.cause(), &order.intent.head, order.visit(), w, b)
            }
        }
        if order.intent.action == "escalate" && order.intent.waits == Some(For::Family) {
            // Record the family wait after the alarm so it is the visible wait.
            let park = Draft::new(
                "evt.coordinator.decision",
                json!({"trigger":order.trigger,"action":"park","rule":"ready-review",
                    "state":"applied","for":"family","to":null,"candidates":[],
                    "reason":order.intent.reason}),
            )
            .v(2)
            .id(format!("family-{}", order.id))
            .about(order.about(&j.row.task));
            if self.kept.on_record(hub, &park).await?.is_none() {
                check(*rev).await?;
                self.kept.publish(hub, park).await?;
            }
        }
        Ok(Delivery::Sent)
    }
}
