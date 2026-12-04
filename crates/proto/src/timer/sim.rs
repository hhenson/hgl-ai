//! A scripted world around [`step`]: the bucket with its fence (TIMER-18), the
//! memory stream with its deliveries, the notes stream, registrants and a client, on
//! scripted time. The named cases of docs/design.md §10.9 drive it by hand; the
//! explorer runs every order of its events up to a bound. Every write, publish and
//! start is checked against TIMER-10's guarantees as it happens, and every explored
//! state is drained and checked for one recorded outcome per fire.
//!
//! What is modelled, not real: the bucket (its identity and stream sequence as the
//! fence; the live store is hgl-ai#787), the memory stream (dedup by message id while
//! held, redelivery after `ack_wait`), `HGL_NOTES` (dedup by id, the original sequence
//! on a duplicate), registrants with lease tokens, and the executor, which carries out
//! one event's effects in order and may be stopped (the rest is lost) or paused (a
//! successor takes over; the rest is carried out later and its first write is fenced)
//! after any one of them.

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::hash::{Hash, Hasher};

    use crate::timer::fire::*;
    use crate::timer::schedule::{Schedule, Secs};
    use crate::timer::wire::{BODY_MAX, DATA_MAX};

    const OWNER: &str = "train";
    const NAME: &str = "train-hgl-ai";
    const CTRL: &str = "controller-timer";
    const T0: Secs = 1_000_000;
    const MAX_RUN: Secs = 100;
    const NOT_AFTER: Secs = 40;

    fn call_spec(period: Secs) -> Spec {
        Spec {
            schedule: Schedule::After { period, first: 30 },
            delivery: Delivery::Call {
                data: "step hgl-ai".into(),
            },
            max_run: MAX_RUN,
            not_after: NOT_AFTER,
            misfire: Misfire::Once,
            grace: 600,
        }
    }

    fn ok() -> Report {
        Report {
            outcome: Outcome::Ok,
            exit: Some(0),
            ms: 5,
            detail: "landed".into(),
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct Msg {
        fire: FireMsg,
        /// The registrant token holding this delivery, until it is acknowledged.
        holder: Option<u64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum Job {
        Pulled,
        Claiming { key: ReqKey, first_sent: Secs },
        Running { admission: ReqKey },
        Reporting { key: ReqKey },
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct Reg {
        token: u64,
        job: Option<(FireMsg, Job)>,
    }

    /// A generator that lost its lease while stalled, with the records it last read and
    /// the rest of the event it was carrying out when it was paused.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct Stale {
        view: View,
        created: Created,
        chain: u64,
        pending: Vec<Effect>,
    }

    /// Where the executor's run of one event's effects is cut: a stop (the process ends;
    /// the rest is lost) or a pause (a successor takes the lease, and the rest waits to be
    /// carried out by the former holder). Both count effects, writes and publishes alike.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Cut {
        Stop(usize),
        Pause(usize),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Who {
        Current,
        Stale,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Run {
        Done,
        Stopped,
        Paused,
        Fenced,
    }

    /// The bucket's creation time in most cases: the day before the first event.
    const CREATED: Created = (T0 as Created - 86_400) * 1_000_000_000;

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct World {
        now: Secs,
        store: View,
        gen_up: bool,
        /// The bucket identity and expected last sequence the holder in office holds its
        /// lease for; cleared when it stops or is paused and bound again on `start`.
        lease: Option<(Created, u64)>,
        stale: Option<Stale>,
        intake: Vec<Request>,
        stream: Vec<Msg>,
        notes: BTreeMap<String, u64>,
        pending_ack: Option<(Gen, u64, Vec<u64>)>,
        /// The last is the holder of `timer.reg.<owner>`; an earlier one is paused.
        regs: Vec<Reg>,
        next_token: u64,
        next_id: u32,
        client_last: Option<Request>,
        seats: Vec<(String, String)>,
        // What happened, for the checks.
        actions: Vec<(Gen, u64, ReqKey)>,
        admitted: BTreeMap<ReqKey, (Gen, u64, Secs)>,
        allocated: BTreeSet<(Gen, u64)>,
        outcomes: BTreeMap<(Gen, u64), Status>,
        /// Fires an admission write was made for.
        claimed: BTreeSet<(Gen, u64)>,
        /// Client requests sent: each is answered.
        asked: BTreeMap<ReqKey, Request>,
        alerts: Vec<Alert>,
        refused_writes: u32,
        /// Publishes by a former holder after a takeover (TIMER-18 permits them).
        late_publishes: u32,
    }

    impl World {
        fn new(spec: Spec) -> World {
            Self::in_bucket(spec, CREATED)
        }

        /// A timer registered in a bucket created at `created`.
        fn in_bucket(spec: Spec, created: Created) -> World {
            let mut w = Self::bare(created);
            w.client(Command::Put { r#gen: None, spec });
            w.intake_all();
            w
        }

        /// The world before any registration.
        fn bare(created: Created) -> World {
            World {
                now: T0,
                store: View {
                    created,
                    ..View::default()
                },
                gen_up: true,
                lease: Some((created, 0)),
                stale: None,
                intake: Vec::new(),
                stream: Vec::new(),
                notes: BTreeMap::new(),
                pending_ack: None,
                regs: vec![Reg {
                    token: 1,
                    job: None,
                }],
                next_token: 2,
                next_id: 0,
                client_last: None,
                seats: vec![
                    ("controller".into(), "controller".into()),
                    ("triage".into(), "triage".into()),
                ],
                actions: Vec::new(),
                admitted: BTreeMap::new(),
                allocated: BTreeSet::new(),
                outcomes: BTreeMap::new(),
                claimed: BTreeSet::new(),
                asked: BTreeMap::new(),
                alerts: Vec::new(),
                refused_writes: 0,
                late_publishes: 0,
            }
        }

        fn st(&self) -> &St {
            self.store.st.as_ref().expect("st")
        }

        fn cur_gen(&self) -> Gen {
            self.store.def.as_ref().map_or(Gen::default(), |d| d.r#gen)
        }

        fn fire(&self) -> Option<&InFlight> {
            self.store.st.as_ref().and_then(|s| s.fire.as_ref())
        }

        fn holder(&self) -> u64 {
            self.regs.last().expect("a registrant").token
        }

        fn env(&self) -> Env {
            Env {
                now: self.now,
                owner: OWNER.into(),
                name: NAME.into(),
                reg_lease: Some(self.holder()),
                seats: self.seats.clone(),
            }
        }

        fn key(&mut self, requester: &str) -> ReqKey {
            self.next_id += 1;
            ReqKey {
                requester: requester.into(),
                id: format!("r{}", self.next_id),
            }
        }

        // ---- the generator ------------------------------------------------------------

        fn effects_of(&self, who: Who, ev: &Event) -> usize {
            let view = match who {
                Who::Current => &self.store,
                Who::Stale => &self.stale.as_ref().expect("stale").view,
            };
            step(view, &self.env(), ev).len()
        }

        /// Carries out one event's effects in order, stopping after effect `stop_after`.
        fn run(&mut self, who: Who, ev: &Event, stop_after: Option<usize>) -> Run {
            self.run_cut(who, ev, stop_after.map(Cut::Stop))
        }

        fn acquire_lease(&mut self) {
            self.gen_up = true;
            self.lease = Some((self.store.created, self.store.seq));
        }

        fn run_cut(&mut self, who: Who, ev: &Event, cut: Option<Cut>) -> Run {
            let (view, created, chain) = match who {
                Who::Current => {
                    assert!(self.gen_up, "the generator is down");
                    let (created, chain) = self.lease.expect("the holder in office has no lease");
                    (self.store.clone(), created, chain)
                }
                Who::Stale => {
                    let s = self.stale.as_ref().expect("stale");
                    (s.view.clone(), s.created, s.chain)
                }
            };
            let effects = step(&view, &self.env(), ev);
            self.exec(who, Some(ev), effects, (created, chain), cut)
        }

        /// The former holder resumes the event it was paused in.
        fn stale_resume(&mut self) -> Run {
            let s = self.stale.as_ref().expect("stale");
            let (pending, ident) = (s.pending.clone(), (s.created, s.chain));
            self.exec(Who::Stale, None, pending, ident, None)
        }

        /// The executor: one effect at a time, each write fenced (TIMER-18).
        fn exec(
            &mut self,
            who: Who,
            ev: Option<&Event>,
            effects: Vec<Effect>,
            (created, mut chain): (Created, u64),
            cut: Option<Cut>,
        ) -> Run {
            let mut acks: Option<(Gen, u64, Vec<u64>)> = None;
            let mut rest = effects.into_iter();
            let mut done = 0;
            loop {
                match cut {
                    Some(Cut::Stop(k)) if k == done => {
                        self.stop(who);
                        return Run::Stopped;
                    }
                    Some(Cut::Pause(k)) if k == done => {
                        assert_eq!(who, Who::Current);
                        self.pause_holder(rest.collect(), created, chain);
                        return Run::Paused;
                    }
                    _ => {}
                }
                let Some(e) = rest.next() else {
                    break;
                };
                done += 1;
                match e {
                    Effect::Write(w) => {
                        // TIMER-18: the expected last sequence in the bucket it holds the
                        // lease for; a bucket made again is another, whatever its sequence.
                        if self.store.created != created || self.store.seq != chain {
                            // Refused; the holder stops.
                            self.refused_writes += 1;
                            self.stop(who);
                            return Run::Fenced;
                        }
                        self.check_write(&w, ev);
                        apply(&mut self.store, &w);
                        chain = self.store.seq;
                        if who == Who::Current {
                            self.lease = Some((created, chain));
                        }
                        self.after_write(&w);
                    }
                    Effect::Publish(p) => self.publish(who, p, &mut acks),
                    Effect::Alert(a) => self.alerts.push(a),
                }
            }
            if who == Who::Stale {
                // It wrote nothing more: what it read was stale, and it changed nothing.
                self.stale = None;
                return Run::Done;
            }
            if acks.is_some() {
                self.pending_ack = acks;
            }
            if let Some(st) = &self.store.st {
                assert!(armed(st), "TIMER-6: unarmed after {ev:?}: {st:?}");
            }
            Run::Done
        }

        fn stop(&mut self, who: Who) {
            match who {
                Who::Current => {
                    self.gen_up = false;
                    self.lease = None;
                    self.pending_ack = None;
                }
                Who::Stale => self.stale = None,
            }
        }

        fn publish(&mut self, who: Who, p: Publish, acks: &mut Option<(Gen, u64, Vec<u64>)>) {
            let f = match &p {
                Publish::Fire(f) | Publish::Note { fire: f, .. } => f.clone(),
            };
            assert!(
                self.allocated.contains(&(f.r#gen, f.seq)),
                "a publish of a fire never written"
            );
            if who == Who::Stale {
                // TIMER-18: a former holder may still publish a fire it wrote ahead while
                // in office. Nothing here decides by it: the generator in office refuses
                // its claim, and the notes stream its duplicate.
                self.late_publishes += 1;
            } else {
                // TIMER-10: a fire comes only from a registered timer at its current
                // generation, and only the fire `st` holds.
                let st = self.store.st.as_ref().expect("publish without st");
                assert_eq!(self.cur_gen(), f.r#gen, "publish of an old generation");
                assert_eq!(st.r#gen, f.r#gen);
                assert_eq!(
                    st.fire.as_ref().map(|x| x.seq),
                    Some(f.seq),
                    "publish of a fire st does not hold"
                );
                let held = st.fire.as_ref().expect("fire");
                let note = matches!(
                    self.store.def.as_ref().map(|d| &d.spec.delivery),
                    Some(Delivery::Note { .. })
                );
                assert_eq!(note, matches!(p, Publish::Note { .. }), "delivery mismatch");
                if !note {
                    // Published, or again, only while a claim could be admitted.
                    if held.claimed_at.is_some() {
                        assert!(self.now < held.deadline, "republished past the deadline");
                    } else {
                        assert!(self.now <= held.not_after, "republished past not_after");
                    }
                } else {
                    assert!(
                        self.now <= held.not_after,
                        "a note published past not_after"
                    );
                    assert!(
                        held.recipients.iter().any(
                            |r| matches!(&p, Publish::Note { recipient, .. } if recipient == r)
                        )
                    );
                }
            }
            match p {
                Publish::Fire(f) => {
                    // The memory stream drops a message id it still holds.
                    if !self.stream.iter().any(|m| m.fire.msg_id() == f.msg_id()) {
                        self.stream.push(Msg {
                            fire: f,
                            holder: None,
                        });
                    }
                }
                Publish::Note { recipient, fire } => {
                    let id = format!("{}.{recipient}", fire.msg_id());
                    assert_eq!(
                        Publish::Note {
                            recipient,
                            fire: fire.clone()
                        }
                        .msg_id(),
                        id
                    );
                    // HGL_NOTES: the 24 h dedup window answers a duplicate with the original.
                    let n = self.notes.len() as u64 + 1;
                    let seq = *self.notes.entry(id).or_insert(n);
                    if who == Who::Current {
                        let a = acks.get_or_insert((fire.r#gen, fire.seq, Vec::new()));
                        a.2.push(seq);
                    }
                }
            }
        }

        /// Checks before a write is applied.
        fn check_write(&mut self, w: &Write, ev: Option<&Event>) {
            // TIMER-4: `def`, then its armed `st`, then the result that accepts it.
            if let Write::Req { result, .. } = w
                && let Answer::Accepted { r#gen } | Answer::Unchanged { r#gen } = result.answer
                && self.store.def.as_ref().is_some_and(|d| d.r#gen == r#gen)
            {
                let st = self.store.st.as_ref().filter(|s| s.r#gen == r#gen);
                assert!(
                    st.is_some_and(armed),
                    "{:?} answered before its st: {:?}",
                    result.answer,
                    self.store.st
                );
            }
            // TIMER-4: a marker is never replaced or deleted before its answer exists.
            if !matches!(w, Write::Req { .. } | Write::PurgeReq { .. }) {
                let mut next = self.store.clone();
                apply(&mut next, w);
                let kept: Vec<ReqKey> = markers(&next).into_iter().map(|m| m.key).collect();
                for m in markers(&self.store) {
                    if !kept.contains(&m.key) && self.now - m.at < RESULT_KEEP {
                        assert!(
                            self.store.req.contains_key(&m.key),
                            "a marker dropped unanswered: {m:?} by {w:?}"
                        );
                    }
                }
            }
            match w {
                Write::Req { key, result } => {
                    assert!(
                        !self.store.req.contains_key(key),
                        "a result was rewritten: {key:?}"
                    );
                    if let Answer::Admitted { r#gen, seq, .. } = &result.answer {
                        let deadline = self.st().fire.as_ref().map_or(0, |f| f.deadline);
                        self.admitted.insert(key.clone(), (*r#gen, *seq, deadline));
                        // Admission only of the fire st holds, unsettled, before its deadline.
                        let st = self.st();
                        let f = st.fire.as_ref().expect("admitted without a fire");
                        assert_eq!((st.r#gen, f.seq), (*r#gen, *seq));
                        assert!(self.now < f.deadline, "admitted at or past the deadline");
                        assert!(f.claimed_at.is_some());
                        assert!(
                            !self.outcomes.contains_key(&(*r#gen, *seq)),
                            "admitted after settlement"
                        );
                        assert!(matches!(st.life, Life::Live | Life::Finished { .. }));
                    }
                }
                Write::DeleteSt { r#gen } => {
                    if let Some(st) = self.store.st.as_ref().filter(|s| s.r#gen == *r#gen) {
                        assert!(
                            !st.owes() && st.fire.is_none(),
                            "removal of an st that owes: {st:?}"
                        );
                        assert!(matches!(st.life, Life::Removing(_)));
                    }
                }
                Write::St(new) => {
                    if let Some(nf) = &new.fire {
                        let old = self
                            .store
                            .st
                            .as_ref()
                            .and_then(|o| o.fire.as_ref().filter(|_| o.r#gen == new.r#gen))
                            .filter(|of| of.seq == nf.seq);
                        if let Some(of) = old {
                            assert_eq!(of.deadline, nf.deadline, "the deadline moved");
                            if of.report_by.is_some() {
                                assert_eq!(of.report_by, nf.report_by, "report_by set twice");
                            }
                            if nf.admits > of.admits {
                                // An admission: a claim by the owner under the current lease.
                                let Some(Event::Request(Request {
                                    signer,
                                    command: Command::Claim { lease, .. },
                                    ..
                                })) = ev
                                else {
                                    panic!("an admission without a claim: {ev:?}");
                                };
                                assert_eq!(signer, OWNER);
                                assert_eq!(*lease, self.holder(), "admitted under a former lease");
                                assert!(
                                    matches!(
                                        self.store.def.as_ref().map(|d| &d.spec.delivery),
                                        Some(Delivery::Call { .. })
                                    ),
                                    "a note admitted as a call"
                                );
                                assert!(self.now < nf.deadline);
                                if of.claimed_at.is_none() {
                                    assert!(
                                        self.now <= nf.not_after,
                                        "a first claim past not_after"
                                    );
                                }
                            }
                        }
                    }
                    if let Some(old) = self.store.st.as_ref() {
                        let manual = new.fire.as_ref().filter(|f| {
                            !f.scheduled && old.fire.as_ref().map(|o| o.seq) != Some(f.seq)
                        });
                        if manual.is_some() && old.r#gen == new.r#gen && old.queued.is_none() {
                            assert_eq!(old.next, new.next, "a manual fire moved the schedule");
                        }
                    }
                }
                _ => {}
            }
        }

        fn after_write(&mut self, w: &Write) {
            match w {
                Write::St(st) => {
                    if let Some(f) = &st.fire {
                        let id = (st.r#gen, f.seq);
                        if f.claimed_at.is_some() {
                            self.claimed.insert(id);
                        }
                        if !self.allocated.contains(&id) {
                            if let Some(last) = self.allocated.iter().next_back() {
                                assert!(
                                    id > *last,
                                    "TIMER-7: order by gen then seq: {id:?} after {last:?}"
                                );
                            }
                            self.allocated.insert(id);
                        }
                    }
                    // A one-shot missed at its time and a note with no target are settled
                    // in the write that allocates them.
                    for e in &st.recent {
                        let id = (e.r#gen, e.seq);
                        if matches!(e.status, Status::Missed | Status::NoTarget)
                            && !self.allocated.contains(&id)
                        {
                            if let Some(last) = self.allocated.iter().next_back() {
                                assert!(id > *last, "TIMER-7: {id:?} after {last:?}");
                            }
                            self.allocated.insert(id);
                        }
                    }
                    let mut seen = BTreeSet::new();
                    for e in &st.recent {
                        let id = (e.r#gen, e.seq);
                        assert!(seen.insert(id), "two entries for one fire: {id:?}");
                        assert!(
                            self.allocated.contains(&id),
                            "an outcome for a fire never issued: {id:?}"
                        );
                        // An admitted fire ends by its result or its deadline, never as one
                        // that nobody claimed.
                        let unclaimed_end = matches!(e.status, Status::Expired | Status::Missed)
                            || (e.status == Status::Superseded
                                && !e.timed_out
                                && e.report.is_none());
                        assert!(
                            !(unclaimed_end && self.claimed.contains(&id)),
                            "an admitted fire settled as unclaimed: {e:?}"
                        );
                        match self.outcomes.get(&id) {
                            None => {
                                self.outcomes.insert(id, e.status);
                            }
                            Some(s) if *s == e.status => {}
                            // Only a late `done` changes an entry, and only a timeout's.
                            Some(Status::Timeout) if e.late && e.done_at.is_some() => {
                                self.outcomes.insert(id, e.status);
                            }
                            Some(s) => panic!("{id:?} settled twice: {s:?} then {:?}", e.status),
                        }
                    }
                    assert!(
                        st.fire
                            .as_ref()
                            .is_none_or(|f| !self.outcomes.contains_key(&(st.r#gen, f.seq))),
                        "a settled fire is in flight again"
                    );
                }
                Write::DeleteSt { .. } => {
                    // Every fire was settled before its st went.
                    for id in &self.allocated {
                        assert!(
                            self.outcomes.contains_key(id),
                            "removed with {id:?} unsettled"
                        );
                    }
                }
                _ => {}
            }
        }

        fn tick(&mut self) -> Run {
            self.run(Who::Current, &Event::Tick, None)
        }

        fn start(&mut self, stream_lost: bool) -> Run {
            self.acquire_lease();
            self.run(Who::Current, &Event::Start { stream_lost }, None)
        }

        /// Handles the oldest request; it stays in the intake when the generator stops.
        fn intake(&mut self, stop_after: Option<usize>) -> Run {
            let r = self.intake[0].clone();
            let out = self.run(Who::Current, &Event::Request(r), stop_after);
            if out == Run::Done {
                self.intake.remove(0);
            }
            out
        }

        fn intake_all(&mut self) {
            while !self.intake.is_empty() && self.gen_up {
                self.intake(None);
            }
        }

        fn ack_notes(&mut self) -> Run {
            let (g, seq, seqs) = self.pending_ack.take().expect("acks");
            self.run(
                Who::Current,
                &Event::NotesAcked {
                    r#gen: g,
                    seq,
                    stream_seqs: seqs,
                },
                None,
            )
        }

        /// A new generator takes the lease: its epoch write moves the bucket's sequence,
        /// and it starts (TIMER-10's recovery runs at a new lease). The former one keeps
        /// what it read and may resume.
        fn takeover(&mut self) {
            let (created, chain) = self.lease.expect("the holder in office has no lease");
            self.pause_holder(Vec::new(), created, chain);
        }

        /// The holder in office pauses with `pending` effects of its event still to carry
        /// out, and a successor takes the lease.
        fn pause_holder(&mut self, pending: Vec<Effect>, created: Created, chain: u64) {
            self.stale = Some(Stale {
                view: self.store.clone(),
                created,
                chain,
                pending,
            });
            self.store.seq += 1;
            self.gen_up = false;
            self.lease = None;
            self.pending_ack = None;
        }

        fn hub_restart(&mut self) -> Run {
            self.stream.clear();
            self.intake.clear();
            self.pending_ack = None;
            self.start(true)
        }

        // ---- the client ----------------------------------------------------------------

        fn client(&mut self, command: Command) -> ReqKey {
            let key = self.key(CTRL);
            let r = Request {
                key: key.clone(),
                owner: OWNER.into(),
                signer: CTRL.into(),
                signed_at: self.now,
                command,
            };
            self.client_last = Some(r.clone());
            self.asked.insert(key.clone(), r.clone());
            self.intake.push(r);
            key
        }

        fn client_repeat(&mut self) {
            let r = self.client_last.clone().expect("a request");
            self.intake.push(r);
        }

        fn answer(&self, key: &ReqKey) -> Option<Answer> {
            self.store.req.get(key).map(|r| r.answer.clone())
        }

        // ---- registrants -----------------------------------------------------------------

        fn reg_pull(&mut self) -> bool {
            let token = self.holder();
            let i = self.regs.len() - 1;
            if self.regs[i].job.is_some() {
                return false;
            }
            let Some(m) = self.stream.iter_mut().find(|m| m.holder.is_none()) else {
                return false;
            };
            m.holder = Some(token);
            self.regs[i].job = Some((m.fire.clone(), Job::Pulled));
            true
        }

        fn reg_claim(&mut self, i: usize) {
            let (fire, job) = self.regs[i].job.clone().expect("job");
            assert_eq!(job, Job::Pulled);
            let key = self.key(OWNER);
            self.intake.push(Request {
                key: key.clone(),
                owner: OWNER.into(),
                signer: OWNER.into(),
                signed_at: self.now,
                command: Command::Claim {
                    r#gen: fire.r#gen,
                    seq: fire.seq,
                    lease: self.regs[i].token,
                },
            });
            self.regs[i].job = Some((
                fire,
                Job::Claiming {
                    key,
                    first_sent: self.now,
                },
            ));
        }

        /// Reads the answer to its claim or `done`, if there is one, and acts on it.
        fn reg_read(&mut self, i: usize) -> bool {
            let Some((fire, job)) = self.regs[i].job.clone() else {
                return false;
            };
            let token = self.regs[i].token;
            match job {
                Job::Claiming { key, first_sent } => {
                    let Some(a) = self.answer(&key) else {
                        return false;
                    };
                    match a {
                        Answer::Admitted { start_within, .. } => {
                            if self.now - first_sent < start_within {
                                self.start_action(&fire, &key);
                                self.regs[i].job = Some((fire, Job::Running { admission: key }));
                            } else {
                                // Read too late: no start; a new claim decides again.
                                self.regs[i].job = Some((fire, Job::Pulled));
                            }
                        }
                        Answer::Refused(Refusal::Holder) => {
                            // Handed back for the successor.
                            self.release(&fire, token, false);
                            self.regs[i].job = None;
                        }
                        _ => {
                            self.release(&fire, token, true);
                            self.regs[i].job = None;
                        }
                    }
                    true
                }
                Job::Reporting { key } => {
                    let Some(a) = self.answer(&key) else {
                        return false;
                    };
                    // A recorded result is answered from its entry, never as stale.
                    let recorded = self.store.st.as_ref().is_some_and(|s| {
                        s.recent.iter().any(|e| {
                            (e.r#gen, e.seq) == (fire.r#gen, fire.seq) && e.done_at.is_some()
                        })
                    });
                    assert!(
                        !(recorded && a == Answer::Refused(Refusal::Stale)),
                        "a recorded done answered stale"
                    );
                    assert!(
                        matches!(
                            a,
                            Answer::Recorded
                                | Answer::RecordedLate
                                | Answer::RecordedSuperseded
                                | Answer::Refused(Refusal::Stale)
                        ),
                        "a done got {a:?}"
                    );
                    self.release(&fire, token, true);
                    self.regs[i].job = None;
                    true
                }
                Job::Pulled | Job::Running { .. } => false,
            }
        }

        fn start_action(&mut self, fire: &FireMsg, admission: &ReqKey) {
            let (g, seq, deadline) = *self.admitted_entry(admission);
            assert_eq!((g, seq), (fire.r#gen, fire.seq));
            // The start is decided before the deadline, without a shared clock.
            assert!(
                self.now < deadline,
                "a start decided at or past the deadline"
            );
            assert!(
                self.actions.iter().all(|(_, _, k)| k != admission),
                "one admission started two actions"
            );
            self.actions.push((g, seq, admission.clone()));
        }

        fn admitted_entry(&self, key: &ReqKey) -> &(Gen, u64, Secs) {
            self.admitted.get(key).expect("admitted by the generator")
        }

        fn release(&mut self, fire: &FireMsg, token: u64, ack: bool) {
            let id = fire.msg_id();
            if ack {
                self.stream
                    .retain(|m| !(m.fire.msg_id() == id && m.holder == Some(token)));
            } else {
                for m in self.stream.iter_mut().filter(|m| m.fire.msg_id() == id) {
                    if m.holder == Some(token) {
                        m.holder = None;
                    }
                }
            }
        }

        fn reg_finish(&mut self, i: usize, report: Report) {
            let (fire, job) = self.regs[i].job.clone().expect("job");
            assert!(matches!(job, Job::Running { .. }));
            let key = self.key(OWNER);
            self.intake.push(Request {
                key: key.clone(),
                owner: OWNER.into(),
                signer: OWNER.into(),
                signed_at: self.now,
                command: Command::Done {
                    r#gen: fire.r#gen,
                    seq: fire.seq,
                    report,
                },
            });
            self.regs[i].job = Some((fire, Job::Reporting { key }));
        }

        /// Sends its outstanding request again: the same id while it may still be used.
        fn reg_repeat(&mut self, i: usize) -> bool {
            let Some((fire, job)) = self.regs[i].job.clone() else {
                return false;
            };
            let key = match job {
                Job::Claiming { key, first_sent } => {
                    if self.now - first_sent >= START_WITHIN {
                        self.regs[i].job = Some((fire, Job::Pulled));
                        return true;
                    }
                    key
                }
                Job::Reporting { key } => key,
                _ => return false,
            };
            let r = self.sent(&key).expect("a request sent before");
            self.intake.push(r);
            true
        }

        fn sent(&self, key: &ReqKey) -> Option<Request> {
            // Rebuilt from the job: the registrant keeps its request.
            let (fire, _) = self
            .regs
            .iter()
            .filter_map(|r| r.job.as_ref())
            .find(|(_, j)| matches!(j, Job::Claiming { key: k, .. } | Job::Reporting { key: k } if k == key))?;
            let reg = self
                .regs
                .iter()
                .find(|r| r.job.as_ref().is_some_and(|(f, _)| f == fire))?;
            let command = match &reg.job.as_ref()?.1 {
                Job::Claiming { .. } => Command::Claim {
                    r#gen: fire.r#gen,
                    seq: fire.seq,
                    lease: reg.token,
                },
                _ => Command::Done {
                    r#gen: fire.r#gen,
                    seq: fire.seq,
                    report: ok(),
                },
            };
            Some(Request {
                key: key.clone(),
                owner: OWNER.into(),
                signer: OWNER.into(),
                signed_at: self.now,
                command,
            })
        }

        /// The lease holder stops (or is paused): a successor takes `timer.reg.<owner>`.
        fn reg_stop(&mut self) {
            if self.regs.len() == 2 {
                self.regs.remove(0);
            }
            let token = self.next_token;
            self.next_token += 1;
            self.regs.push(Reg { token, job: None });
        }

        /// `ack_wait` passed for a delivery no live holder runs.
        fn redeliver(&mut self) -> bool {
            let cur = self.holder();
            let mut any = false;
            for m in self.stream.iter_mut() {
                if m.holder.is_some_and(|h| h != cur) {
                    m.holder = None;
                    any = true;
                }
            }
            any
        }

        fn advance_to(&mut self, t: Secs) {
            assert!(t >= self.now);
            self.now = t;
        }

        /// Instants at which something the timer decides by changes.
        fn instants(&self) -> Vec<Secs> {
            let mut v = Vec::new();
            if let Some(st) = &self.store.st {
                v.extend(st.next);
                if let Some(f) = &st.fire {
                    v.extend([f.not_after + 1, f.deadline, f.report_by()]);
                }
                if let Some(p) = &st.prev {
                    v.push(p.report_by);
                }
            }
            for r in &self.regs {
                if let Some((_, Job::Claiming { first_sent, .. })) = &r.job {
                    v.push(first_sent + START_WITHIN);
                }
            }
            v.retain(|&t| t > self.now);
            v.sort_unstable();
            v.dedup();
            v
        }

        // ---- drain and final checks ----------------------------------------------------

        /// Lets every party run correctly to quiescence: paused processes never resume.
        fn drain(&mut self) {
            self.stale = None;
            while self.regs.len() > 1 {
                self.regs.remove(0);
            }
            self.redeliver();
            let fires_before = self.allocated.clone();
            for _ in 0..300 {
                if !self.gen_up {
                    self.start(false);
                    continue;
                }
                if self.pending_ack.is_some() {
                    self.ack_notes();
                    continue;
                }
                if !self.intake.is_empty() {
                    self.intake(None);
                    continue;
                }
                // A client sends the same request id again when no result came (TIMER-4).
                let lost = self
                    .asked
                    .iter()
                    .find(|(k, _)| !self.store.req.contains_key(*k));
                if let Some((_, r)) = lost {
                    self.intake.push(r.clone());
                    continue;
                }
                let i = self.regs.len() - 1;
                if self.reg_read(i) {
                    continue;
                }
                match self.regs[i].job.clone() {
                    Some((_, Job::Pulled)) => {
                        self.reg_claim(i);
                        continue;
                    }
                    Some((_, Job::Running { .. })) => {
                        self.reg_finish(i, ok());
                        continue;
                    }
                    Some(_) => {
                        if self.reg_repeat(i) {
                            continue;
                        }
                    }
                    None => {
                        if self.reg_pull() {
                            continue;
                        }
                    }
                }
                self.tick();
                let settled = fires_before.iter().all(|id| self.outcomes.contains_key(id));
                let quiet = self
                    .store
                    .st
                    .as_ref()
                    .is_none_or(|s| s.fire.is_none() && s.prev.is_none())
                    && self.regs[i].job.is_none()
                    && self.intake.is_empty();
                if settled && quiet {
                    return;
                }
                // Wait: for a repeat interval of a pending request, else the next instant.
                let pending = self.regs[i].job.is_some();
                let next = self.instants().into_iter().next();
                match (pending, next) {
                    (true, Some(t)) => self.advance_to(t.min(self.now + 20)),
                    (true, None) => self.advance_to(self.now + 20),
                    (false, Some(t)) => self.advance_to(t),
                    (false, None) => return,
                }
            }
            panic!("no quiescence: {self:#?}");
        }

        /// TIMER-10's guarantees at quiescence.
        fn check_final(&self) {
            for id in &self.allocated {
                assert!(
                    self.outcomes.contains_key(id),
                    "fire {id:?} has no recorded outcome"
                );
            }
            for (g, seq, _) in &self.actions {
                assert!(self.outcomes.contains_key(&(*g, *seq)));
                assert!(
                    self.allocated.contains(&(*g, *seq)),
                    "an action without a fire"
                );
            }
            // Every client request is answered (none of these runs reach the purge).
            if self.now < T0 + RESULT_KEEP {
                for k in self.asked.keys() {
                    assert!(self.store.req.contains_key(k), "{k:?} never answered");
                }
            }
            // A repeat only by a fresh admission; never more starts than admissions.
            let mut per_fire: BTreeMap<(Gen, u64), usize> = BTreeMap::new();
            for (g, seq, _) in &self.actions {
                *per_fire.entry((*g, *seq)).or_default() += 1;
            }
            for (id, n) in per_fire {
                let admits = self
                    .admitted
                    .values()
                    .filter(|(g, s, _)| (*g, *s) == id)
                    .count();
                assert!(n <= admits, "{id:?}: {n} actions for {admits} admissions");
            }
            if let Some(st) = &self.store.st {
                assert!(armed(st), "unarmed at rest: {st:?}");
                if st.life == Life::Live && st.paused_until.is_none() {
                    assert!(st.next.is_some() || st.fire.is_some(), "TIMER-6");
                }
            }
        }
    }

    // ---- the explorer ----------------------------------------------------------------------

    /// Events of the bound, each used at most once on a path (TIMER-10's list in §10.9).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    enum Once {
        Cancel,
        Edit,
        Recreate,
        ManualFire,
        ClientRepeat,
        RegRepeat,
        RegStop,
        Redeliver,
        Takeover,
        StaleResume,
        HubRestart,
        GenStop,
        /// A second stop, during the restart that follows the first.
        StopAgain,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Move {
        Tick(Option<usize>),
        Intake(Option<usize>),
        Start(Option<usize>),
        AckNotes,
        Advance(Secs),
        Pull,
        Claim(usize),
        Read(usize),
        Finish(usize),
        Repeat(usize),
        Cancel,
        Edit,
        Recreate,
        ManualFire,
        ClientRepeat,
        RegStop,
        Redeliver,
        Takeover,
        /// The holder pauses after this many effects of a tick, and a successor takes over.
        PauseTick(usize),
        PauseIntake(usize),
        StaleTick,
        StaleIntake,
        /// The former holder carries out the rest of the event it was paused in.
        StaleResume,
        HubRestart,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct Node {
        w: World,
        used: BTreeSet<Once>,
    }

    struct Bound {
        depth: usize,
        once: BTreeSet<Once>,
    }

    fn stop_variants(n: usize, can_stop: bool) -> Vec<Option<usize>> {
        let mut v = vec![None];
        if can_stop {
            v.extend((0..=n).map(Some));
        }
        v
    }

    fn moves(n: &Node, b: &Bound) -> Vec<(Move, Option<Once>)> {
        let w = &n.w;
        let can = |o: Once| b.once.contains(&o) && !n.used.contains(&o);
        let mut out: Vec<(Move, Option<Once>)> = Vec::new();
        let stop = |k: Option<usize>| {
            if k.is_some() {
                Some(Once::GenStop)
            } else {
                None
            }
        };
        if w.gen_up {
            let k = w.effects_of(Who::Current, &Event::Tick);
            for s in stop_variants(k, can(Once::GenStop)) {
                out.push((Move::Tick(s), stop(s)));
            }
            if let Some(r) = w.intake.first() {
                let k = w.effects_of(Who::Current, &Event::Request(r.clone()));
                for s in stop_variants(k, can(Once::GenStop)) {
                    out.push((Move::Intake(s), stop(s)));
                }
            }
            if w.pending_ack.is_some() {
                out.push((Move::AckNotes, None));
            }
        } else {
            let k = w.effects_of(Who::Current, &Event::Start { stream_lost: false });
            for s in stop_variants(k, can(Once::StopAgain)) {
                out.push((Move::Start(s), s.map(|_| Once::StopAgain)));
            }
        }
        for t in w.instants().into_iter().take(3) {
            out.push((Move::Advance(t), None));
        }
        let last = w.regs.len() - 1;
        if w.regs[last].job.is_none() && w.stream.iter().any(|m| m.holder.is_none()) {
            out.push((Move::Pull, None));
        }
        for (i, r) in w.regs.iter().enumerate() {
            match &r.job {
                Some((_, Job::Pulled)) => out.push((Move::Claim(i), None)),
                Some((_, Job::Claiming { key, .. })) => {
                    if w.store.req.contains_key(key) {
                        out.push((Move::Read(i), None));
                    }
                    if can(Once::RegRepeat) {
                        out.push((Move::Repeat(i), Some(Once::RegRepeat)));
                    }
                }
                Some((_, Job::Running { .. })) => out.push((Move::Finish(i), None)),
                Some((_, Job::Reporting { key })) => {
                    if w.store.req.contains_key(key) {
                        out.push((Move::Read(i), None));
                    }
                    if can(Once::RegRepeat) {
                        out.push((Move::Repeat(i), Some(Once::RegRepeat)));
                    }
                }
                None => {}
            }
        }
        let has_def = w.store.def.is_some();
        if w.gen_up {
            if can(Once::Cancel) && has_def {
                out.push((Move::Cancel, Some(Once::Cancel)));
            }
            if can(Once::Edit) && has_def {
                out.push((Move::Edit, Some(Once::Edit)));
            }
            if can(Once::Recreate) && !has_def {
                out.push((Move::Recreate, Some(Once::Recreate)));
            }
            if can(Once::ManualFire) && has_def {
                out.push((Move::ManualFire, Some(Once::ManualFire)));
            }
            if can(Once::ClientRepeat) && w.client_last.is_some() {
                out.push((Move::ClientRepeat, Some(Once::ClientRepeat)));
            }
            if can(Once::Takeover) && w.stale.is_none() {
                out.push((Move::Takeover, Some(Once::Takeover)));
                // Paused between two effects of an event, a publish among them.
                let k = w.effects_of(Who::Current, &Event::Tick);
                for c in 1..k {
                    out.push((Move::PauseTick(c), Some(Once::Takeover)));
                }
                if let Some(r) = w.intake.first() {
                    let k = w.effects_of(Who::Current, &Event::Request(r.clone()));
                    for c in 1..k {
                        out.push((Move::PauseIntake(c), Some(Once::Takeover)));
                    }
                }
            }
            if can(Once::HubRestart) {
                out.push((Move::HubRestart, Some(Once::HubRestart)));
            }
        }
        if let Some(stale) = w.stale.as_ref().filter(|_| can(Once::StaleResume)) {
            if stale.pending.is_empty() {
                out.push((Move::StaleTick, Some(Once::StaleResume)));
                if !w.intake.is_empty() {
                    out.push((Move::StaleIntake, Some(Once::StaleResume)));
                }
            } else {
                out.push((Move::StaleResume, Some(Once::StaleResume)));
            }
        }
        if can(Once::RegStop) {
            out.push((Move::RegStop, Some(Once::RegStop)));
        }
        if can(Once::Redeliver)
            && w.stream
                .iter()
                .any(|m| m.holder.is_some_and(|h| h != w.holder()))
        {
            out.push((Move::Redeliver, Some(Once::Redeliver)));
        }
        out
    }

    fn apply_move(w: &mut World, m: &Move) {
        match m {
            Move::Tick(s) => {
                w.run(Who::Current, &Event::Tick, *s);
            }
            Move::Intake(s) => {
                w.intake(*s);
            }
            Move::Start(s) => {
                w.acquire_lease();
                w.run(Who::Current, &Event::Start { stream_lost: false }, *s);
            }
            Move::AckNotes => {
                w.ack_notes();
            }
            Move::Advance(t) => w.advance_to(*t),
            Move::Pull => {
                w.reg_pull();
            }
            Move::Claim(i) => w.reg_claim(*i),
            Move::Read(i) => {
                w.reg_read(*i);
            }
            Move::Finish(i) => w.reg_finish(*i, ok()),
            Move::Repeat(i) => {
                w.reg_repeat(*i);
            }
            Move::Cancel => {
                let g = w.cur_gen();
                w.client(Command::Cancel { r#gen: g });
            }
            Move::Edit => {
                let g = w.cur_gen();
                w.client(Command::Put {
                    r#gen: Some(g),
                    spec: call_spec(240),
                });
            }
            Move::Recreate => {
                w.client(Command::Put {
                    r#gen: None,
                    spec: call_spec(180),
                });
            }
            Move::ManualFire => {
                let g = w.cur_gen();
                w.client(Command::Fire { r#gen: g });
            }
            Move::ClientRepeat => w.client_repeat(),
            Move::RegStop => w.reg_stop(),
            Move::Redeliver => {
                w.redeliver();
            }
            Move::Takeover => w.takeover(),
            Move::PauseTick(c) => {
                w.run_cut(Who::Current, &Event::Tick, Some(Cut::Pause(*c)));
            }
            Move::PauseIntake(c) => {
                // The request stays in the intake, unacknowledged, for the successor.
                let r = w.intake[0].clone();
                w.run_cut(Who::Current, &Event::Request(r), Some(Cut::Pause(*c)));
            }
            Move::StaleResume => {
                w.stale_resume();
            }
            Move::StaleTick => {
                w.run(Who::Stale, &Event::Tick, None);
            }
            Move::StaleIntake => {
                let r = w.intake[0].clone();
                w.run(Who::Stale, &Event::Request(r), None);
            }
            Move::HubRestart => {
                w.hub_restart();
            }
        }
    }

    /// Depth first, holding only the current path's worlds: memory is the seen set, not
    /// a layer of worlds. Each state remembers the least depth it was reached at and is
    /// expanded again when reached with more depth left, so every state within the bound
    /// is reached, as breadth first would. Each state is checked when first reached, then
    /// drained and checked again.
    fn explore(start: World, b: &Bound) -> (usize, BTreeMap<String, usize>) {
        struct Walk<'a> {
            b: &'a Bound,
            seen: HashMap<u64, usize>,
            states: usize,
            kinds: BTreeMap<String, usize>,
            path: Vec<Move>,
        }
        fn digest(n: &Node) -> u64 {
            let mut h = DefaultHasher::new();
            n.hash(&mut h);
            h.finish()
        }
        fn walk(x: &mut Walk<'_>, n: &Node, depth: usize) {
            if depth == x.b.depth {
                return;
            }
            for (m, once) in moves(n, x.b) {
                let mut c = n.clone();
                if let Some(o) = once {
                    c.used.insert(o);
                }
                let name = format!("{m:?}");
                let kind = name.split('(').next().unwrap_or("").to_string();
                *x.kinds.entry(kind).or_default() += 1;
                x.path.push(m.clone());
                let seen = &mut x.seen;
                let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    apply_move(&mut c.w, &m);
                    let h = digest(&c);
                    match seen.get(&h) {
                        Some(&d) if d <= depth + 1 => (false, false),
                        Some(_) => {
                            seen.insert(h, depth + 1);
                            (true, false)
                        }
                        None => {
                            seen.insert(h, depth + 1);
                            let mut d = c.w.clone();
                            d.drain();
                            d.check_final();
                            (true, true)
                        }
                    }
                }));
                match checked {
                    Ok((expand, fresh)) => {
                        x.states += usize::from(fresh);
                        if expand {
                            walk(x, &c, depth + 1);
                        }
                    }
                    Err(e) => {
                        eprintln!("failing path from the start state: {:?}", x.path);
                        std::panic::resume_unwind(e);
                    }
                }
                x.path.pop();
            }
        }
        let root = Node {
            w: start,
            used: BTreeSet::new(),
        };
        let mut x = Walk {
            b,
            seen: HashMap::new(),
            states: 0,
            kinds: BTreeMap::new(),
            path: Vec::new(),
        };
        x.seen.insert(digest(&root), 0);
        walk(&mut x, &root, 0);
        (x.states, x.kinds)
    }

    fn bound(depth: usize, once: &[Once]) -> Bound {
        Bound {
            depth,
            once: once.iter().copied().collect(),
        }
    }

    /// A call timer, fired and pulled: the start of most cases.
    fn fired() -> World {
        fired_in(CREATED)
    }

    fn fired_in(created: Created) -> World {
        let mut w = due_in(created);
        w.tick();
        assert!(w.fire().is_some());
        w
    }

    /// A call timer whose first slot is due and not yet fired.
    fn due() -> World {
        due_in(CREATED)
    }

    fn due_in(created: Created) -> World {
        let mut w = World::in_bucket(call_spec(180), created);
        let next = w.st().next.expect("armed at registration");
        w.advance_to(next);
        w
    }

    /// The events of §10.9's list, in groups of four or five; every order of each group,
    /// interleaved with every progress move, up to the group's depth. A group that starts
    /// before the fire covers a holder paused between its allocation and its publish.
    type Group = (&'static [Once], usize, fn() -> World);
    const CALL_GROUPS: &[Group] = {
        use Once::*;
        &[
            (
                &[GenStop, RegStop, Redeliver, RegRepeat, ClientRepeat],
                11,
                fired,
            ),
            (&[Cancel, Edit, GenStop, RegRepeat], 11, fired),
            (&[Cancel, Recreate, RegStop, Redeliver], 11, fired),
            (&[Takeover, StaleResume, GenStop, Cancel], 11, fired),
            (&[Takeover, StaleResume, Cancel, RegStop], 11, due),
            (&[ManualFire, ClientRepeat, GenStop, Edit], 10, fired),
            (&[ManualFire, Takeover, StaleResume, Edit], 10, due),
            (&[HubRestart, RegStop, Redeliver, Cancel], 10, fired),
            (&[Edit, GenStop, StopAgain, ClientRepeat], 10, fired),
            (&[ManualFire, GenStop, StopAgain, RegStop], 10, fired),
        ]
    };

    const NOTE_ONCE: &[Once] = {
        use Once::*;
        &[
            GenStop,
            Cancel,
            Edit,
            ManualFire,
            HubRestart,
            ClientRepeat,
            Takeover,
            StaleResume,
        ]
    };

    /// Runs every group `shallower` steps short of its depth; returns the states checked.
    fn explore_calls(shallower: usize) -> usize {
        let mut total = 0;
        for (once, depth, start) in CALL_GROUPS {
            let (n, kinds) = explore(start(), &bound(depth - shallower, once));
            for k in ["Tick", "Intake", "Advance", "Claim", "Read", "Finish"] {
                assert!(kinds.contains_key(k), "{once:?} never took {k}");
            }
            if once.contains(&Once::Takeover) {
                for k in ["PauseTick", "PauseIntake", "StaleResume"] {
                    assert!(kinds.contains_key(k), "{once:?} never took {k}");
                }
            }
            total += n;
        }
        total
    }

    /// A role note to two seats, so a cut between its publishes is a partial fan-out;
    /// and one to a role no live seat has, whose fires are `no-target`.
    fn explore_notes(depth: usize) -> usize {
        let mut total = 0;
        for role in ["controller", "nobody"] {
            let spec = Spec {
                delivery: Delivery::Note {
                    to: NoteTarget::Role(role.into()),
                    body: "check the blocked seat".into(),
                },
                ..call_spec(600)
            };
            let mut w = World::new(spec);
            w.seats.push(("controller-2".into(), "controller".into()));
            let next = w.st().next.unwrap();
            w.advance_to(next);
            total += explore(w, &bound(depth, NOTE_ONCE)).0;
        }
        total
    }

    /// The unit tier's bound: about twenty seconds unoptimised.
    #[test]
    fn explore_every_order_of_a_calls_events() {
        let n = explore_calls(3);
        assert!(n > 5_000, "{n}");
    }

    #[test]
    fn explore_every_order_of_a_notes_events() {
        let n = explore_notes(7);
        assert!(n > 200, "{n}");
    }

    /// The full bound: about six minutes with `--release`, within a 32G cap.
    #[test]
    #[ignore = "deep bound: cargo test -p hgl-ai-proto --release -- --ignored explore_deep"]
    fn explore_deep() {
        let n = explore_calls(0);
        assert!(n > 1_000_000, "{n}");
        let n = explore_notes(10);
        assert!(n > 1_000, "{n}");
    }

    // ---- the named cases of §10.9 -------------------------------------------------------------

    fn pull_claim_read(w: &mut World) -> ReqKey {
        assert!(w.reg_pull(), "nothing to pull");
        let i = w.regs.len() - 1;
        w.reg_claim(i);
        w.intake_all();
        let key = match &w.regs[i].job {
            Some((_, Job::Claiming { key, .. })) => key.clone(),
            j => panic!("{j:?}"),
        };
        w.reg_read(i);
        key
    }

    fn last_job(w: &World) -> Option<&Job> {
        w.regs.last().unwrap().job.as_ref().map(|(_, j)| j)
    }

    fn entry(w: &World, seq: u64) -> Entry {
        w.st()
            .recent
            .iter()
            .find(|e| e.seq == seq)
            .cloned()
            .expect("entry")
    }

    /// PC-10: a stop after each write of every step, on the generator, then a restart:
    /// one action per fire, or a repeat only by a fresh admission.
    #[test]
    fn stop_between_each_pair_of_steps_then_restart() {
        // Around the publish: the allocation write, the publish, `running`.
        let base = {
            let mut w = World::new(call_spec(180));
            let next = w.st().next.unwrap();
            w.advance_to(next);
            w
        };
        let k = base.effects_of(Who::Current, &Event::Tick);
        assert!(k >= 2);
        for stop in 0..=k {
            let mut w = base.clone();
            w.run(Who::Current, &Event::Tick, Some(stop));
            w.start(false);
            assert_eq!(
                w.allocated.len(),
                1,
                "stop {stop}: one fire, never a second slot"
            );
            assert_eq!(w.stream.len(), 1, "stop {stop}: published once by id");
            w.drain();
            w.check_final();
            assert_eq!(w.actions.len(), 1, "stop {stop}");
        }
        // Around the admission write: before it, and after it before the answer.
        for stop in [0, 1] {
            let mut w = fired();
            assert!(w.reg_pull());
            w.reg_claim(0);
            w.intake(Some(stop));
            assert!(w.answer(&w.intake[0].key).is_none());
            w.start(false);
            w.intake_all();
            w.reg_read(0);
            assert!(
                matches!(last_job(&w), Some(Job::Running { .. })),
                "stop {stop}"
            );
            assert_eq!(w.fire().unwrap().admits, stop as u32 + 1);
            w.drain();
            w.check_final();
            assert_eq!(w.actions.len(), 1);
        }
        // Around the `done` record: before it, and after it before the answer.
        for stop in [0, 1] {
            let mut w = fired();
            pull_claim_read(&mut w);
            w.reg_finish(0, ok());
            w.intake(Some(stop));
            w.start(false);
            w.intake_all();
            assert!(w.reg_read(0));
            assert_eq!(entry(&w, 1).status, Status::Ok);
            assert_eq!(w.actions.len(), 1);
        }
        // On the registrant: stopped after `admitted`, before or during the action.
        let mut w = fired();
        pull_claim_read(&mut w);
        w.reg_stop();
        w.redeliver();
        pull_claim_read(&mut w);
        assert_eq!(
            w.actions.len(),
            2,
            "redelivered before the deadline: it runs again"
        );
        w.drain();
        w.check_final();
    }

    /// A stop between `def` and `st`, then a restart or the retried `put`.
    #[test]
    fn stop_between_def_and_st_then_restart_or_retried_put() {
        for retry in [false, true] {
            let mut w = World::new(call_spec(180));
            let g0 = w.cur_gen();
            let k = w.client(Command::Put {
                r#gen: Some(g0),
                spec: call_spec(240),
            });
            w.intake(Some(1));
            assert!(w.st().r#gen < w.cur_gen(), "def written, st not");
            w.acquire_lease();
            if retry {
                w.intake_all();
            } else {
                w.start(false);
            }
            assert_eq!(w.st().r#gen, w.cur_gen());
            assert!(w.st().next.is_some(), "st has a next");
            w.intake_all();
            assert_eq!(w.answer(&k), Some(Answer::Accepted { r#gen: w.cur_gen() }));
        }
    }

    /// A retried `fire` with one request id allocates one `seq`.
    #[test]
    fn retried_fire_with_one_request_id_allocates_one_seq() {
        let mut w = World::new(call_spec(180));
        let g = w.cur_gen();
        let k = w.client(Command::Fire { r#gen: g });
        let n = w.effects_of(Who::Current, &Event::Request(w.intake[0].clone()));
        for stop in 1..=n {
            let mut x = w.clone();
            x.intake(Some(stop));
            x.start(false);
            x.client_repeat();
            x.intake_all();
            assert_eq!(x.allocated.len(), 1, "stop {stop}");
            assert_eq!(x.answer(&k), Some(Answer::Fired { seq: 1 }));
        }
    }

    /// A changed schedule while a fire runs: the old result is `superseded`.
    #[test]
    fn changed_schedule_while_a_fire_runs_old_result_superseded() {
        let mut w = fired();
        pull_claim_read(&mut w);
        let g0 = w.cur_gen();
        let k = w.client(Command::Put {
            r#gen: Some(g0),
            spec: call_spec(240),
        });
        w.intake_all();
        let g1 = w.cur_gen();
        assert_eq!(w.answer(&k), Some(Answer::Accepted { r#gen: g1 }));
        assert!(g1 > g0);
        assert_eq!(w.st().prev.as_ref().map(|p| p.seq), Some(1));
        assert!(w.st().next.is_some(), "the new gen takes next at once");
        // Another edit while the result is owed is `busy`.
        let k2 = w.client(Command::Put {
            r#gen: Some(g1),
            spec: call_spec(300),
        });
        w.intake_all();
        assert_eq!(w.answer(&k2), Some(Answer::Refused(Refusal::Busy)));
        w.reg_finish(0, ok());
        w.intake_all();
        w.reg_read(0);
        let e = entry(&w, 1);
        assert_eq!((e.r#gen, e.status), (g0, Status::Superseded));
        assert_eq!(e.report.map(|r| r.outcome), Some(Outcome::Ok));
        assert!(w.st().prev.is_none());
        // An unclaimed fire is settled at once.
        let mut w = fired();
        let g0 = w.cur_gen();
        w.client(Command::Put {
            r#gen: Some(g0),
            spec: call_spec(240),
        });
        w.intake_all();
        assert_eq!(entry(&w, 1).status, Status::Superseded);
        assert!(w.st().prev.is_none());
        w.drain();
        w.check_final();
        assert!(w.actions.is_empty());
    }

    /// PC-11: two generators on one timer: one fire. A holder that confirms its lease,
    /// stalls and resumes after a successor's epoch has its `st` write refused; its late
    /// publish never happens, and the registrant drops a copy it already had.
    #[test]
    fn two_generators_one_fire_stalled_holder_refused() {
        let mut w = World::new(call_spec(180));
        let next = w.st().next.unwrap();
        w.advance_to(next);
        w.takeover();
        w.start(false);
        assert_eq!(w.allocated.len(), 1);
        assert_eq!(w.run(Who::Stale, &Event::Tick, None), Run::Fenced);
        assert_eq!(w.refused_writes, 1);
        assert_eq!(w.allocated.len(), 1, "one fire");
        assert_eq!(w.stream.len(), 1);
        w.drain();
        w.check_final();
        assert_eq!(w.actions.len(), 1);
    }

    /// TIMER-18: a holder that stalls before its first `def` write and resumes after a
    /// takeover has that write refused, and the successor arms nothing from it.
    #[test]
    fn stalled_holder_def_write_refused_successor_arms_nothing() {
        let mut w = World::new(call_spec(180));
        w.client(Command::Put {
            r#gen: Some(w.cur_gen()),
            spec: call_spec(240),
        });
        let before = w.store.def.clone();
        w.takeover();
        let r = w.intake[0].clone();
        assert_eq!(w.run(Who::Stale, &Event::Request(r), None), Run::Fenced);
        assert_eq!(w.store.def, before, "nothing of the stale put landed");
        w.intake.clear();
        w.start(false);
        assert_eq!(w.store.def, before);
        assert_eq!(w.st().r#gen, before.unwrap().r#gen);
    }

    /// Overlap: a slow call across two slots of an `every` timer gives one catch-up fire
    /// and one miss under `once`, none under `skip`; a manual fire meanwhile is queued
    /// once; a result after its `timeout` is `late`.
    #[test]
    fn overlap_catch_up_once_skip_queued_manual_and_late_result() {
        for misfire in [Misfire::Once, Misfire::Skip] {
            let spec = Spec {
                schedule: Schedule::Every {
                    period: 40,
                    offset: 0,
                },
                misfire,
                ..call_spec(0)
            };
            let mut w = World::new(spec);
            let s1 = w.st().next.unwrap();
            w.advance_to(s1);
            w.tick();
            pull_claim_read(&mut w);
            // Two slots come due while it runs.
            w.advance_to(s1 + 80);
            w.tick();
            assert_eq!(w.allocated.len(), 1, "one fire in flight");
            w.reg_finish(0, ok());
            w.intake_all();
            w.reg_read(0);
            match misfire {
                Misfire::Once => {
                    assert_eq!(w.allocated.len(), 2, "one catch-up");
                    assert_eq!(w.st().misses, 1);
                    assert_eq!(w.fire().unwrap().due, s1 + 80, "for the newest slot");
                }
                Misfire::Skip => {
                    assert_eq!(w.allocated.len(), 1, "none");
                    assert_eq!(w.st().misses, 2);
                }
            }
            assert_eq!(w.st().next, Some(s1 + 120));
        }
        // A manual fire while one runs is queued, once, and goes in place of the catch-up.
        let mut w = fired();
        pull_claim_read(&mut w);
        let g = w.cur_gen();
        let a = w.client(Command::Fire { r#gen: g });
        let b = w.client(Command::Fire { r#gen: g });
        w.intake_all();
        assert_eq!(w.answer(&a), Some(Answer::Queued));
        assert_eq!(w.answer(&b), Some(Answer::Queued));
        w.reg_finish(0, ok());
        w.intake_all();
        assert_eq!(w.allocated.len(), 2, "queued once");
        assert!(!w.fire().unwrap().scheduled);
        // A result after its timeout is `late`.
        let mut w = fired();
        pull_claim_read(&mut w);
        let deadline = w.fire().unwrap().deadline;
        w.advance_to(deadline);
        w.tick();
        assert_eq!(entry(&w, 1).status, Status::Timeout);
        w.reg_finish(0, ok());
        w.intake_all();
        w.reg_read(0);
        let e = entry(&w, 1);
        assert!(e.late && e.status == Status::Ok);
    }

    fn note_world(to: NoteTarget, schedule: Schedule) -> World {
        let spec = Spec {
            schedule,
            delivery: Delivery::Note {
                to,
                body: "look at the ready queue".into(),
            },
            ..call_spec(600)
        };
        World::new(spec)
    }

    /// A note's id and time: manual and `after` fires; two timers, one text, one seat,
    /// one second: two notes; a role's recipients are the same on a retry after a
    /// partial fan-out.
    #[test]
    fn note_id_and_time_and_role_recipients_on_retry() {
        let mut w = note_world(
            NoteTarget::Role("triage".into()),
            Schedule::After {
                period: 600,
                first: 30,
            },
        );
        let g = w.cur_gen();
        w.client(Command::Fire { r#gen: g });
        w.intake_all();
        let f = w.fire().unwrap().clone();
        assert_eq!(
            f.due, w.now,
            "a manual fire's due is the instant of its write"
        );
        assert!(
            crate::parse_stamp(&crate::utc_stamp(
                chrono::DateTime::from_timestamp(f.due, 0).unwrap()
            ))
            .is_some()
        );
        assert_eq!(f.recipients, vec!["triage".to_string()]);
        w.ack_notes();
        assert_eq!(entry(&w, 1).status, Status::Published);
        let next = w.st().next.unwrap();
        w.advance_to(next);
        // A partial fan-out: stopped after the first of two publishes; the hosts change
        // before the retry; the recorded set is kept and each recipient has one note.
        w.seats.push(("triage-2".into(), "triage".into()));
        w.run(Who::Current, &Event::Tick, Some(2));
        assert_eq!(w.notes.len(), 2, "the manual note and one of the two");
        let recorded = w.fire().unwrap().recipients.clone();
        assert_eq!(recorded, vec!["triage".to_string(), "triage-2".to_string()]);
        w.seats.push(("triage-3".into(), "triage".into()));
        w.start(false);
        w.ack_notes();
        let e = entry(&w, 2);
        assert_eq!(e.stream_seqs.len(), recorded.len(), "same set on the retry");
        assert_eq!(w.notes.len(), 3, "once each");
        // Two timers with one text to one seat in one second are two notes.
        let a = FireMsg {
            owner: "console".into(),
            name: "status".into(),
            r#gen: Gen {
                created: CREATED,
                rev: 1,
            },
            seq: 1,
            due: T0,
            not_after: T0 + 40,
            data: String::new(),
        };
        let b = FireMsg {
            name: "status-2".into(),
            ..a.clone()
        };
        let ida = Publish::Note {
            recipient: "controller".into(),
            fire: a,
        }
        .msg_id();
        let idb = Publish::Note {
            recipient: "controller".into(),
            fire: b,
        }
        .msg_id();
        assert_ne!(ida, idb);
        assert_eq!(
            ida,
            format!("timer.console.status.g{CREATED}-1.1.controller")
        );
    }

    /// TIMER-21: a note timer is `idle` with `published` and the note's sequence once
    /// the hub acknowledged the publish, with no `timeout`; two ticks are two fires.
    #[test]
    fn note_published_with_sequence_and_two_ticks_are_two_fires() {
        let mut w = note_world(
            NoteTarget::Seat("controller".into()),
            Schedule::Every {
                period: 300,
                offset: 0,
            },
        );
        for i in 1..=2u64 {
            let next = w.st().next.unwrap();
            w.advance_to(next);
            w.tick();
            assert_eq!(w.st().phase, Phase::Firing);
            w.ack_notes();
            assert_eq!(w.st().phase, Phase::Idle);
            let e = entry(&w, i);
            assert_eq!(e.status, Status::Published);
            assert_eq!(e.stream_seqs, vec![i]);
        }
        let far = w.now + 10 * MAX_RUN;
        w.advance_to(far);
        w.tick();
        assert!(w.st().recent.iter().all(|e| e.status != Status::Timeout));
    }

    /// Note recovery, with the original message id each time.
    #[test]
    fn note_recovery_keeps_the_original_message_id() {
        let base = {
            let mut w = note_world(
                NoteTarget::Seat("controller".into()),
                Schedule::After {
                    period: 600,
                    first: 30,
                },
            );
            let next = w.st().next.unwrap();
            w.advance_to(next);
            w
        };
        // Stopped in `firing` before any publish, restarted inside `not_after`: once.
        let mut w = base.clone();
        w.run(Who::Current, &Event::Tick, Some(1));
        assert!(w.notes.is_empty());
        w.start(false);
        w.ack_notes();
        assert_eq!(w.notes.len(), 1);
        assert_eq!(entry(&w, 1).status, Status::Published);
        // Stopped after the publish: the republish is a duplicate; still one note.
        let mut w = base.clone();
        w.tick();
        w.pending_ack = None;
        w.gen_up = false;
        w.start(false);
        w.ack_notes();
        assert_eq!(w.notes.len(), 1);
        assert_eq!(
            entry(&w, 1).stream_seqs,
            vec![1],
            "answered with the original"
        );
        // Restarted past `not_after`: nothing published, `unconfirmed`.
        let mut w = base;
        w.run(Who::Current, &Event::Tick, Some(1));
        let na = w.fire().unwrap().not_after;
        w.advance_to(na + 1);
        w.start(false);
        assert!(w.notes.is_empty());
        assert_eq!(entry(&w, 1).status, Status::Unconfirmed);
        assert!(w.st().next.is_some(), "after re-arms on unconfirmed");
    }

    /// Recovery with the registrant alive across a generator restart: a claimed call
    /// past `not_after` and inside `max_run` stays `running` and its result is recorded;
    /// a one-shot that ends `missed` or `timeout` is listed for 24 h.
    #[test]
    fn recovery_keeps_a_claimed_call_and_lists_one_shots_for_a_day() {
        let mut w = fired();
        pull_claim_read(&mut w);
        w.gen_up = false;
        let na = w.fire().unwrap().not_after;
        w.advance_to(na + 5);
        w.start(false);
        assert_eq!(w.st().phase, Phase::Running);
        w.reg_finish(0, ok());
        w.intake_all();
        w.reg_read(0);
        assert_eq!(entry(&w, 1).status, Status::Ok);

        for timeout in [false, true] {
            let at = T0 + 100;
            let spec = Spec {
                schedule: Schedule::At { at },
                ..call_spec(0)
            };
            let mut w = World::new(spec);
            w.advance_to(at);
            w.tick();
            if timeout {
                pull_claim_read(&mut w);
                let d = w.fire().unwrap().deadline;
                w.advance_to(d);
            } else {
                let na = w.fire().unwrap().not_after;
                w.advance_to(na + 1);
            }
            w.tick();
            let status = if timeout {
                Status::Timeout
            } else {
                Status::Missed
            };
            assert_eq!(entry(&w, 1).status, status);
            assert!(matches!(w.st().life, Life::Finished { .. }));
            if !timeout {
                let g = w.cur_gen();
                assert!(w.alerts.contains(&Alert::Missed { r#gen: g, seq: 1 }));
            }
            let t = w.now;
            w.advance_to(t + FINISHED_KEEP - 1);
            w.tick();
            assert!(w.store.st.is_some(), "listed for 24 h");
            w.advance_to(t + FINISHED_KEEP);
            w.tick();
            assert!(
                w.store.st.is_none() && w.store.def.is_none(),
                "then removed"
            );
        }
    }

    /// A fire first delivered after its `not_after` starts no work.
    #[test]
    fn a_fire_first_delivered_after_not_after_starts_no_work() {
        let mut w = fired();
        let na = w.fire().unwrap().not_after;
        w.advance_to(na + 1);
        assert!(w.reg_pull());
        w.reg_claim(0);
        w.intake_all();
        w.reg_read(0);
        assert!(w.actions.is_empty());
        assert!(last_job(&w).is_none(), "acknowledged, nothing done");
    }

    /// A name cancelled and registered again: a `claim` or `done` for its earlier `gen`
    /// is refused and the first call of the new one runs.
    #[test]
    fn a_name_cancelled_and_registered_again_refuses_the_old_generation() {
        let mut w = fired();
        let g0 = w.cur_gen();
        assert!(w.reg_pull());
        let c = w.client(Command::Cancel { r#gen: g0 });
        w.intake_all();
        assert_eq!(w.answer(&c), Some(Answer::Accepted { r#gen: g0 }));
        assert!(w.store.def.is_none() && w.store.st.is_none());
        w.client(Command::Put {
            r#gen: None,
            spec: call_spec(180),
        });
        w.intake_all();
        let g1 = w.cur_gen();
        assert!(g1 > g0, "a gen is never used twice");
        // The old claim is refused; an old `done` is stale.
        w.reg_claim(0);
        w.intake_all();
        w.reg_read(0);
        assert!(w.actions.is_empty());
        let k = w.key(OWNER);
        w.intake.push(Request {
            key: k.clone(),
            owner: OWNER.into(),
            signer: OWNER.into(),
            signed_at: w.now,
            command: Command::Done {
                r#gen: g0,
                seq: 1,
                report: ok(),
            },
        });
        w.intake_all();
        assert_eq!(w.answer(&k), Some(Answer::Refused(Refusal::Stale)));
        let next = w.st().next.unwrap();
        w.advance_to(next);
        w.tick();
        pull_claim_read(&mut w);
        assert_eq!(w.actions.len(), 1);
        assert_eq!(w.actions[0].0, g1);
        // An old cancel repeated after its result was purged is expired, never decided.
        w.advance_to(T0 + RESULT_KEEP + 1000);
        w.tick();
        assert!(w.answer(&c).is_none(), "purged");
        w.client_last = Some(Request {
            key: c.clone(),
            owner: OWNER.into(),
            signer: CTRL.into(),
            signed_at: T0,
            command: Command::Cancel { r#gen: g0 },
        });
        w.client_repeat();
        w.intake_all();
        assert_eq!(w.answer(&c), Some(Answer::Refused(Refusal::Expired)));
        assert!(w.store.def.is_some());
    }

    /// The paused registrant: it pulls a fire and pauses; the fire is cancelled (or
    /// times out, or expires) and the timer removed; it resumes and claims: refused, no
    /// action. The same with a republished copy in the stream.
    #[test]
    fn the_paused_registrant_is_refused_after_cancel_timeout_or_expiry() {
        for how in ["cancel", "timeout", "expire", "copy"] {
            let mut w = fired();
            assert!(w.reg_pull());
            match how {
                "cancel" | "copy" => {
                    let g = w.cur_gen();
                    w.client(Command::Cancel { r#gen: g });
                    w.intake_all();
                    assert!(w.store.st.is_none(), "removed");
                    if how == "copy" {
                        w.client(Command::Put {
                            r#gen: None,
                            spec: call_spec(180),
                        });
                        w.intake_all();
                        w.hub_restart();
                    }
                }
                "timeout" => {
                    let d = w.fire().unwrap().deadline;
                    w.advance_to(d);
                    w.tick();
                }
                _ => {
                    let na = w.fire().unwrap().not_after;
                    w.advance_to(na + 1);
                    w.tick();
                }
            }
            w.reg_claim(0);
            w.intake_all();
            w.reg_read(0);
            assert!(w.actions.is_empty(), "{how}");
            w.drain();
            w.check_final();
        }
    }

    /// The other order: admitted first, the action runs once, the cancel takes effect at
    /// its `done`; and a `done` sent just before a cancel is recorded `ok`.
    #[test]
    fn claim_before_cancel_runs_once_and_cancel_waits_for_done() {
        for done_first in [false, true] {
            let mut w = fired();
            pull_claim_read(&mut w);
            let g = w.cur_gen();
            if done_first {
                w.reg_finish(0, ok());
            }
            let c = w.client(Command::Cancel { r#gen: g });
            w.intake_all();
            if !done_first {
                assert_eq!(w.answer(&c), Some(Answer::Cancelling { r#gen: g }));
                assert!(matches!(w.st().life, Life::Cancelling(_)));
                w.reg_finish(0, ok());
                w.intake_all();
            }
            assert_eq!(
                w.outcomes.get(&(g, 1)),
                Some(&Status::Ok),
                "not cancelled unstarted"
            );
            assert!(w.store.st.is_none(), "removed after the result");
            assert_eq!(w.actions.len(), 1);
            w.reg_read(0);
            assert!(last_job(&w).is_none());
        }
    }

    /// A started call that stops: redelivered before the deadline it runs again; after
    /// the timeout and before the next fire it is refused; an action still running reports
    /// late and its entry reads `ok`, `late`.
    #[test]
    fn a_started_call_that_stops_runs_again_only_before_the_deadline() {
        let mut w = fired();
        pull_claim_read(&mut w);
        w.reg_stop();
        w.redeliver();
        pull_claim_read(&mut w);
        assert_eq!(w.actions.len(), 2);
        let mut w = fired();
        pull_claim_read(&mut w);
        w.reg_stop();
        let d = w.fire().unwrap().deadline;
        w.advance_to(d);
        w.tick();
        w.redeliver();
        pull_claim_read(&mut w);
        assert_eq!(w.actions.len(), 1, "refused after the timeout");
        // The first, still running, reports late.
        w.reg_finish(0, ok());
        w.intake_all();
        w.reg_read(0);
        let e = entry(&w, 1);
        assert_eq!((e.status, e.late), (Status::Ok, true));
    }

    /// A late `done` of an older fire after the next fire was issued is filed in the
    /// older entry, and the next fire is claimed and run once.
    #[test]
    fn a_late_done_of_an_older_fire_is_filed_in_its_entry() {
        let mut w = fired();
        pull_claim_read(&mut w);
        let d = w.fire().unwrap().deadline;
        w.advance_to(d);
        w.tick();
        let next = w.st().next.unwrap();
        w.advance_to(next);
        w.tick();
        assert_eq!(w.fire().unwrap().seq, 2);
        w.reg_finish(0, ok());
        w.intake_all();
        w.reg_read(0);
        assert!(entry(&w, 1).late);
        assert_eq!(w.fire().unwrap().seq, 2, "the next fire stands");
        pull_claim_read(&mut w);
        w.reg_finish(0, ok());
        w.intake_all();
        assert_eq!(w.actions.iter().filter(|a| a.1 == 2).count(), 1);
        assert_eq!(entry(&w, 2).status, Status::Ok);
    }

    /// A `claim` or `done` signed by another user, or for another `gen` or `seq`: refused.
    /// No answer to a `claim`: no action.
    #[test]
    fn a_claim_or_done_from_another_user_or_fire_is_refused() {
        let mut w = fired();
        let g = w.cur_gen();
        let lease = w.holder();
        let cases = [
            (
                "someone",
                Command::Claim {
                    r#gen: g,
                    seq: 1,
                    lease,
                },
                Refusal::Signer,
            ),
            (
                "someone",
                Command::Done {
                    r#gen: g,
                    seq: 1,
                    report: ok(),
                },
                Refusal::Signer,
            ),
            (
                OWNER,
                Command::Claim {
                    r#gen: Gen {
                        rev: g.rev + 1,
                        ..g
                    },
                    seq: 1,
                    lease,
                },
                Refusal::Fire,
            ),
            (
                OWNER,
                Command::Claim {
                    r#gen: g,
                    seq: 2,
                    lease,
                },
                Refusal::Fire,
            ),
            (
                OWNER,
                Command::Claim {
                    r#gen: g,
                    seq: 1,
                    lease: lease + 9,
                },
                Refusal::Holder,
            ),
            (
                OWNER,
                Command::Done {
                    r#gen: g,
                    seq: 1,
                    report: ok(),
                },
                Refusal::Stale,
            ),
            (
                OWNER,
                Command::Done {
                    r#gen: g,
                    seq: 7,
                    report: ok(),
                },
                Refusal::Stale,
            ),
        ];
        for (signer, command, refusal) in cases {
            let k = w.key(signer);
            w.intake.push(Request {
                key: k.clone(),
                owner: OWNER.into(),
                signer: signer.into(),
                signed_at: w.now,
                command,
            });
            w.intake_all();
            assert_eq!(w.answer(&k), Some(Answer::Refused(refusal)));
        }
        assert!(w.fire().unwrap().claimed_at.is_none());
        // No answer: the claim is lost on its way; nothing starts.
        assert!(w.reg_pull());
        w.reg_claim(0);
        w.intake.clear();
        assert!(!w.reg_read(0));
        assert!(w.actions.is_empty());
    }

    /// The generator stops after the admission write and before its answer: the
    /// repeated claim is admitted once more and one action runs.
    #[test]
    fn generator_stop_after_admission_before_answer() {
        let mut w = fired();
        assert!(w.reg_pull());
        w.reg_claim(0);
        w.intake(Some(1));
        assert_eq!(w.fire().unwrap().admits, 1);
        w.start(false);
        w.intake_all();
        w.reg_read(0);
        assert_eq!(w.fire().unwrap().admits, 2);
        w.drain();
        w.check_final();
        assert_eq!(w.actions.len(), 1);
    }

    /// A former lease holder resumes after a takeover and receives a `claim`: its `st`
    /// write is refused and it sends no answer.
    #[test]
    fn a_former_holder_receives_a_claim_refused_and_silent() {
        let mut w = fired();
        assert!(w.reg_pull());
        w.reg_claim(0);
        w.takeover();
        let r = w.intake[0].clone();
        assert_eq!(
            w.run(Who::Stale, &Event::Request(r.clone()), None),
            Run::Fenced
        );
        assert!(w.answer(&r.key).is_none(), "no answer");
        assert!(w.fire().unwrap().claimed_at.is_none());
        w.start(false);
        w.intake_all();
        w.reg_read(0);
        assert_eq!(w.actions.len(), 1, "the holder in office admits it");
    }

    /// Permission to start: an `admitted` answer first read after `start_within`, and
    /// one read after the fire timed out, start nothing and lead to a new claim, which is
    /// refused once the fire is settled. A suspended host is the same: the clock the
    /// registrant measures by counts the suspension.
    #[test]
    fn an_admission_read_too_late_starts_nothing() {
        for after_timeout in [false, true] {
            let mut w = fired();
            assert!(w.reg_pull());
            w.reg_claim(0);
            w.intake_all();
            let t = if after_timeout {
                w.fire().unwrap().deadline
            } else {
                w.now + START_WITHIN
            };
            // Suspended (or slow) between sending and reading.
            w.advance_to(t);
            w.tick();
            w.reg_read(0);
            assert!(w.actions.is_empty());
            assert_eq!(last_job(&w), Some(&Job::Pulled), "claims again");
            w.reg_claim(0);
            w.intake_all();
            w.reg_read(0);
            if after_timeout {
                assert!(w.actions.is_empty(), "refused once settled");
                assert!(last_job(&w).is_none());
            } else {
                assert_eq!(w.actions.len(), 1, "a fresh admission inside the deadline");
            }
            w.drain();
            w.check_final();
        }
    }

    /// PC-4: a registrant's `detail` is bounded, redacted and one line before `st`.
    #[test]
    fn a_reported_detail_is_bounded_redacted_and_one_line() {
        let mut w = fired();
        pull_claim_read(&mut w);
        let token = format!("ghp_{}", "x".repeat(36));
        let detail = format!(
            "push failed\nBearer abcdefghijklmnop {token} \x1b[31m{}",
            "é".repeat(300)
        );
        w.reg_finish(0, ok());
        let Some(Request {
            command: Command::Done { report, .. },
            ..
        }) = w.intake.last_mut()
        else {
            panic!("done");
        };
        report.detail = detail;
        w.intake_all();
        let d = entry(&w, 1).report.unwrap().detail;
        assert!(d.len() <= DETAIL_MAX, "{}", d.len());
        assert!(
            !d.contains(&token) && !d.contains("abcdefghijklmnop"),
            "{d}"
        );
        assert!(!d.contains('\n') && !d.contains('\x1b'), "{d}");
    }

    /// An admission near the deadline permits a start only until the deadline: its
    /// `start_within` is what was left, not 30 s.
    #[test]
    fn an_admission_near_the_deadline_permits_a_start_only_until_it() {
        let mut w = fired();
        pull_claim_read(&mut w);
        w.reg_stop();
        let d = w.fire().unwrap().deadline;
        w.advance_to(d - 10);
        w.redeliver();
        assert!(w.reg_pull());
        w.reg_claim(1);
        w.intake_all();
        let Some((_, Job::Claiming { key, .. })) = w.regs[1].job.clone() else {
            panic!("claiming");
        };
        let Some(Answer::Admitted { start_within, .. }) = w.answer(&key) else {
            panic!("admitted");
        };
        assert_eq!(start_within, 10);
        w.advance_to(d);
        w.reg_read(1);
        assert_eq!(w.actions.len(), 1, "read at the deadline: no second start");
    }

    /// Recovery: a deadline that fell while the generator was away is awaited until
    /// 150 s after it became ready, set once; a second restart does not extend it.
    #[test]
    fn report_by_is_set_once_across_restarts() {
        let mut w = fired();
        pull_claim_read(&mut w);
        let d = w.fire().unwrap().deadline;
        w.gen_up = false;
        w.advance_to(d + 50);
        w.start(false);
        assert_eq!(w.fire().unwrap().report_by, Some(d + 50 + OUTAGE_GRACE));
        assert_eq!(w.fire().unwrap().deadline, d, "never moved");
        w.gen_up = false;
        w.advance_to(d + 100);
        w.start(false);
        assert_eq!(w.fire().unwrap().report_by, Some(d + 50 + OUTAGE_GRACE));
        // No claim is admitted past the original deadline; the result is still heard.
        w.reg_finish(0, ok());
        w.intake_all();
        assert_eq!(entry(&w, 1).status, Status::Ok);
        assert!(!entry(&w, 1).late, "handled before the timeout write");
    }

    /// TIMER-6 as a property: every accepted registration has a `next`.
    #[test]
    fn every_accepted_registration_has_a_next() {
        use crate::timer::schedule::{Cron, Span, Window};
        let schedules = vec![
            Schedule::Every {
                period: 60,
                offset: 0,
            },
            Schedule::Every {
                period: 3600,
                offset: 900,
            },
            Schedule::After {
                period: 180,
                first: 30,
            },
            Schedule::At { at: T0 + 10 },
            Schedule::Cron(Cron::new("0 9 * * 1-5", "Europe/London").unwrap()),
            Schedule::Window(
                Window::new(
                    "UTC",
                    vec![Span::parse("mon-fri", "01:00", "04:00").unwrap()],
                    Default::default(),
                )
                .unwrap(),
            ),
        ];
        for s in schedules {
            let mut w = World::new(Spec {
                schedule: s.clone(),
                ..call_spec(0)
            });
            assert!(w.st().next.is_some(), "{s}");
            assert!(armed(w.st()));
            // And through an edit to every other form.
            let g = w.cur_gen();
            w.client(Command::Put {
                r#gen: Some(g),
                spec: Spec {
                    schedule: Schedule::After {
                        period: 90,
                        first: 5,
                    },
                    ..call_spec(0)
                },
            });
            w.intake_all();
            assert!(w.st().next.is_some());
        }
        // A schedule without a next is refused, not accepted unarmed.
        let never = Schedule::Cron(Cron::new("0 0 30 2 *", "UTC").unwrap());
        let mut w = World::new(call_spec(180));
        let k = w.client(Command::Put {
            r#gen: None,
            spec: Spec {
                schedule: never,
                ..call_spec(0)
            },
        });
        w.intake_all();
        assert!(matches!(
            w.answer(&k),
            Some(Answer::Refused(Refusal::Invalid(_)))
        ));
        let k = w.client(Command::Put {
            r#gen: None,
            spec: Spec {
                not_after: MAX_RUN + 1,
                ..call_spec(180)
            },
        });
        w.intake_all();
        assert!(matches!(
            w.answer(&k),
            Some(Answer::Refused(Refusal::Invalid(_)))
        ));
    }

    /// A command's own answer survives the change it made: the `put` that installed B is
    /// not told `stale`; another request id that targets A is.
    #[test]
    fn a_repeated_command_is_answered_from_its_marker() {
        let mut w = World::new(call_spec(180));
        let a = w.cur_gen();
        let k = w.client(Command::Put {
            r#gen: Some(a),
            spec: call_spec(240),
        });
        // Stopped after `def` and `st`, before the result.
        w.intake(Some(2));
        let b = w.cur_gen();
        w.start(false);
        assert_eq!(
            w.answer(&k),
            Some(Answer::Accepted { r#gen: b }),
            "written at start"
        );
        w.client_repeat();
        w.intake_all();
        assert_eq!(w.answer(&k), Some(Answer::Accepted { r#gen: b }));
        let k2 = w.client(Command::Cancel { r#gen: a });
        w.intake_all();
        assert_eq!(w.answer(&k2), Some(Answer::Refused(Refusal::Stale)));
        // A removal stopped between its steps finishes at start, with the cancel's answer.
        let c = w.client(Command::Cancel { r#gen: b });
        let n = w.effects_of(Who::Current, &Event::Request(w.intake[0].clone()));
        for stop in 1..n {
            let mut x = w.clone();
            x.intake(Some(stop));
            x.start(false);
            assert!(x.store.st.is_none() && x.store.def.is_none(), "stop {stop}");
            assert_eq!(
                x.answer(&c),
                Some(Answer::Accepted { r#gen: b }),
                "stop {stop}"
            );
        }
    }

    #[test]
    fn records_round_trip_as_json() {
        let mut w = fired();
        pull_claim_read(&mut w);
        let st = w.st().clone();
        let json = serde_json::to_string(&st).unwrap();
        assert!(json.contains("\"gen\":"), "{json}");
        assert_eq!(serde_json::from_str::<St>(&json).unwrap(), st);
        let def = w.store.def.clone().unwrap();
        assert_eq!(
            serde_json::from_str::<Def>(&serde_json::to_string(&def).unwrap()).unwrap(),
            def
        );
        let msg = w.stream[0].fire.clone();
        assert_eq!(
            msg.msg_id(),
            format!("timer.{OWNER}.{NAME}.g{}.1", w.cur_gen())
        );
    }

    /// #784: a put whose `data` or body is over the wire bound is refused, and
    /// registers nothing.
    #[test]
    fn a_put_with_over_long_data_or_body_is_refused() {
        for (delivery, over) in [
            (
                Delivery::Call {
                    data: "x".repeat(DATA_MAX + 1),
                },
                "data",
            ),
            (
                Delivery::Note {
                    to: NoteTarget::Seat("w27".into()),
                    body: "y".repeat(BODY_MAX + 1),
                },
                "body",
            ),
        ] {
            let mut w = World::bare(CREATED);
            let spec = Spec {
                delivery,
                ..call_spec(180)
            };
            let k = w.client(Command::Put { r#gen: None, spec });
            w.intake_all();
            assert!(
                matches!(w.answer(&k), Some(Answer::Refused(Refusal::Invalid(_)))),
                "{over}"
            );
            assert!(w.store.def.is_none() && w.store.st.is_none(), "{over}");
        }
    }

    // ---- review r5 on #816: each finding's case, by name ------------------------------------

    /// A note to a role with no live seat is `no-target` in the write that allocates it.
    /// A stop at any point and a restart publish nothing, admit no claim and leave the
    /// one outcome `no-target`, scheduled or manual.
    #[test]
    fn a_no_target_note_stays_no_target_across_every_stop() {
        for manual in [false, true] {
            let base = {
                let mut w = note_world(
                    NoteTarget::Role("nobody".into()),
                    Schedule::After {
                        period: 600,
                        first: 30,
                    },
                );
                if manual {
                    let g = w.cur_gen();
                    w.client(Command::Fire { r#gen: g });
                } else {
                    let n = w.st().next.unwrap();
                    w.advance_to(n);
                }
                w
            };
            let ev = if manual {
                Event::Request(base.intake[0].clone())
            } else {
                Event::Tick
            };
            let effects = step(&base.store, &base.env(), &ev);
            assert!(!effects.iter().any(|e| matches!(e, Effect::Publish(_))));
            for stop in 0..=effects.len() {
                let mut w = base.clone();
                if manual {
                    w.intake(Some(stop));
                } else {
                    w.run(Who::Current, &Event::Tick, Some(stop));
                }
                w.start(false);
                w.intake_all();
                assert!(w.stream.is_empty() && w.notes.is_empty(), "stop {stop}");
                assert_eq!(entry(&w, 1).status, Status::NoTarget, "stop {stop}");
                assert!(w.fire().is_none(), "never in flight");
                let k = w.key(OWNER);
                let (g, lease) = (w.cur_gen(), w.holder());
                w.intake.push(Request {
                    key: k.clone(),
                    owner: OWNER.into(),
                    signer: OWNER.into(),
                    signed_at: w.now,
                    command: Command::Claim {
                        r#gen: g,
                        seq: 1,
                        lease,
                    },
                });
                w.intake_all();
                assert_eq!(w.answer(&k), Some(Answer::Refused(Refusal::Fire)));
                assert!(w.st().next.is_some(), "armed");
                w.drain();
                w.check_final();
                assert!(w.actions.is_empty());
            }
        }
    }

    /// Two buckets created within one second (r5's JetStream probe: .182999995 and
    /// .184493078), with the same writes, give different generations and fire ids; a
    /// claim and a `done` delayed from the first bucket's fire are refused by the
    /// generator over the second.
    #[test]
    fn generations_of_two_buckets_never_match() {
        let a = fired_in(CREATED + 182_999_995);
        let mut b = fired_in(CREATED + 184_493_078);
        assert_eq!(a.cur_gen().rev, b.cur_gen().rev, "the same write order");
        assert_ne!(a.cur_gen(), b.cur_gen());
        assert_ne!(a.stream[0].fire.msg_id(), b.stream[0].fire.msg_id());
        let ga = a.cur_gen();
        let key = ReqKey {
            requester: OWNER.into(),
            id: "from-bucket-a".into(),
        };
        let lease = b.holder();
        b.intake.push(Request {
            key: key.clone(),
            owner: OWNER.into(),
            signer: OWNER.into(),
            signed_at: b.now,
            command: Command::Claim {
                r#gen: ga,
                seq: 1,
                lease,
            },
        });
        let done = ReqKey {
            requester: OWNER.into(),
            id: "done-from-bucket-a".into(),
        };
        b.intake.push(Request {
            key: done.clone(),
            owner: OWNER.into(),
            signer: OWNER.into(),
            signed_at: b.now,
            command: Command::Done {
                r#gen: ga,
                seq: 1,
                report: ok(),
            },
        });
        b.intake_all();
        assert_eq!(b.answer(&key), Some(Answer::Refused(Refusal::Fire)));
        assert_eq!(b.answer(&done), Some(Answer::Refused(Refusal::Stale)));
        assert!(b.fire().unwrap().claimed_at.is_none());
        b.drain();
        b.check_final();
        assert!(b.actions.iter().all(|x| x.0 == b.cur_gen()));
    }

    /// Fire request A allocates seq 1 and the generator stops before its result. After
    /// the restart, fire 1 completes and manual fire B runs to completion; A repeated is
    /// answered with its own `seq`, and allocates nothing.
    #[test]
    fn a_manual_fire_answer_survives_a_later_manual_fire() {
        let mut w = World::new(call_spec(180));
        let g = w.cur_gen();
        let a = w.client(Command::Fire { r#gen: g });
        let ra = w.intake[0].clone();
        w.intake(Some(1));
        assert!(w.answer(&a).is_none(), "stopped before the result");
        // A's delivery is lost with the stop; its client repeats it after B.
        w.intake.clear();
        w.start(false);
        assert_eq!(w.answer(&a), Some(Answer::Fired { seq: 1 }));
        pull_claim_read(&mut w);
        w.reg_finish(0, ok());
        w.intake_all();
        w.reg_read(0);
        let b = w.client(Command::Fire { r#gen: g });
        w.intake_all();
        assert_eq!(w.answer(&b), Some(Answer::Fired { seq: 2 }));
        pull_claim_read(&mut w);
        w.reg_finish(0, ok());
        w.intake_all();
        w.reg_read(0);
        w.intake.push(ra);
        w.intake_all();
        assert_eq!(w.answer(&a), Some(Answer::Fired { seq: 1 }));
        assert_eq!(w.allocated.len(), 2, "A allocated once");
    }

    /// Pause A is written and the generator stops before its result; after the restart
    /// resume B succeeds; A repeated is answered `paused` and does not pause again.
    #[test]
    fn a_pause_repeated_after_a_later_resume_changes_nothing() {
        let mut w = World::new(call_spec(180));
        let g = w.cur_gen();
        let until = w.now + 3600;
        let pa = w.client(Command::Pause { r#gen: g, until });
        let ra = w.intake[0].clone();
        w.intake(Some(1));
        assert!(w.answer(&pa).is_none());
        assert_eq!(w.st().paused_until, Some(until));
        // A's delivery is lost with the stop; its client repeats it after B.
        w.intake.clear();
        w.start(false);
        let rb = w.client(Command::Resume { r#gen: g });
        w.intake_all();
        assert_eq!(w.answer(&rb), Some(Answer::Resumed));
        w.intake.push(ra);
        w.intake_all();
        assert_eq!(w.answer(&pa), Some(Answer::Paused));
        assert_eq!(w.st().paused_until, None, "not paused again");
    }

    /// Claim A, edit to one-shot B, finish B before A's report deadline; A's deadline
    /// still writes its `superseded` timeout, and B is removed after its 24 h.
    #[test]
    fn a_displaced_fire_is_settled_after_its_one_shot_finished() {
        let mut w = fired();
        pull_claim_read(&mut w);
        let g0 = w.cur_gen();
        let at = w.now + 10;
        let k = w.client(Command::Put {
            r#gen: Some(g0),
            spec: Spec {
                schedule: Schedule::At { at },
                ..call_spec(0)
            },
        });
        w.intake_all();
        assert!(matches!(w.answer(&k), Some(Answer::Accepted { .. })));
        let report_by = w.st().prev.as_ref().expect("A displaced").report_by;
        // A's registrant stops and never reports; its successor runs B.
        w.reg_stop();
        w.advance_to(at);
        w.tick();
        pull_claim_read(&mut w);
        w.reg_finish(1, ok());
        w.intake_all();
        w.reg_read(1);
        assert!(matches!(w.st().life, Life::Finished { .. }));
        assert!(report_by > w.now, "B finished before A's report deadline");
        w.advance_to(report_by);
        w.tick();
        let a = entry(&w, 1);
        assert_eq!(
            (a.r#gen, a.status, a.timed_out),
            (g0, Status::Superseded, true)
        );
        assert!(w.st().prev.is_none());
        let Life::Finished { at: fin } = w.st().life else {
            panic!("finished");
        };
        w.advance_to(fin + FINISHED_KEEP);
        w.tick();
        assert!(w.store.st.is_none() && w.store.def.is_none(), "removed");
        w.check_final();
    }

    /// An unclaimed call whose deadline fell during an outage is `timeout` at once on
    /// recovery, with the same outcome and re-arm as without the outage.
    #[test]
    fn an_unclaimed_call_past_its_deadline_times_out_at_once_after_an_outage() {
        let mut seen = Vec::new();
        for restart in [false, true] {
            let mut w = fired();
            let d = w.fire().unwrap().deadline;
            if restart {
                w.gen_up = false;
            }
            w.advance_to(d + 1);
            if restart {
                w.start(false);
            } else {
                w.tick();
            }
            let e = entry(&w, 1);
            seen.push((e.status, w.st().next, w.st().fails, w.fire().is_none()));
        }
        assert_eq!(seen[0].0, Status::Timeout);
        assert_eq!(seen[0], seen[1], "the same with and without the outage");
    }

    /// An every-minute timer registered at :59 whose generator stops after `def`: the
    /// restart at :01 past the slot catches that slot up, by the accepted put's time.
    #[test]
    fn a_registration_stopped_before_its_st_keeps_its_first_slot() {
        let spec = Spec {
            schedule: Schedule::Every {
                period: 60,
                offset: 0,
            },
            ..call_spec(0)
        };
        let mut w = World::bare(CREATED);
        let slot = (T0 / 60 + 1) * 60;
        w.advance_to(slot - 1);
        w.client(Command::Put { r#gen: None, spec });
        w.intake(Some(1));
        assert!(w.store.def.is_some() && w.store.st.is_none());
        w.advance_to(slot + 1);
        w.start(false);
        let f = w.fire().expect("the slot is caught up");
        assert_eq!(f.due, slot);
        assert_eq!(w.st().misses, 0);
        assert_eq!(w.st().next, Some(slot + 60));
    }

    /// A note's publish carries its registered body, first and on recovery's republish.
    #[test]
    fn a_note_publish_carries_its_registered_body() {
        let body = "look at the ready queue";
        let mut w = note_world(
            NoteTarget::Seat("controller".into()),
            Schedule::After {
                period: 600,
                first: 30,
            },
        );
        let n = w.st().next.unwrap();
        w.advance_to(n);
        let carries = |effects: &[Effect]| {
            effects.iter().any(
                |e| matches!(e, Effect::Publish(Publish::Note { fire, .. }) if fire.data == body),
            )
        };
        assert!(carries(&step(&w.store, &w.env(), &Event::Tick)));
        w.run(Who::Current, &Event::Tick, Some(1));
        let again = step(&w.store, &w.env(), &Event::Start { stream_lost: false });
        assert!(carries(&again), "the same body on the retry");
    }

    /// A manual fire queued behind a one-shot's scheduled call fires when that call
    /// ends, though the one-shot is then finished.
    #[test]
    fn a_manual_fire_queued_behind_a_one_shot_fires() {
        let at = T0 + 100;
        let mut w = World::new(Spec {
            schedule: Schedule::At { at },
            ..call_spec(0)
        });
        w.advance_to(at);
        w.tick();
        pull_claim_read(&mut w);
        let g = w.cur_gen();
        let q = w.client(Command::Fire { r#gen: g });
        w.intake_all();
        assert_eq!(w.answer(&q), Some(Answer::Queued));
        w.reg_finish(0, ok());
        w.intake_all();
        w.reg_read(0);
        assert!(matches!(w.st().life, Life::Finished { .. }));
        let f = w.fire().expect("the queued fire");
        assert!(!f.scheduled && f.seq == 2);
        pull_claim_read(&mut w);
        w.reg_finish(0, ok());
        w.intake_all();
        w.reg_read(0);
        assert_eq!(entry(&w, 2).status, Status::Ok);
        assert_eq!(w.actions.len(), 2);
        w.drain();
        w.check_final();
    }

    /// A window's `win` follows the whole level: a restart the next day with the same
    /// boolean writes the new interval; a callback in flight across a boundary does not
    /// hold the level back; an edit away from the window retires it.
    #[test]
    fn a_window_level_follows_its_interval_and_an_edit_away_retires_it() {
        use crate::timer::schedule::{Span, Window};
        use chrono::TimeZone;
        let at = |d: u32, h: u32, m: u32, s: u32| {
            chrono::Utc
                .with_ymd_and_hms(2026, 12, d, h, m, s)
                .unwrap()
                .timestamp()
        };
        let win = Window::new(
            "UTC",
            vec![Span::parse("*", "01:00", "02:00").unwrap()],
            Default::default(),
        )
        .unwrap();
        let spec = Spec {
            schedule: Schedule::Window(win.clone()),
            max_run: 7200,
            ..call_spec(0)
        };
        let mut w = World::bare(CREATED);
        w.advance_to(at(7, 0, 0, 0));
        w.client(Command::Put { r#gen: None, spec });
        w.intake_all();
        assert_eq!(w.store.win.as_ref().unwrap().level, win.level(w.now));
        w.gen_up = false;
        w.advance_to(at(8, 0, 1, 40));
        w.start(false);
        let l = w.store.win.as_ref().unwrap().level;
        assert_eq!(l, win.level(w.now));
        assert_eq!(
            l.until,
            Some(at(8, 1, 0, 0)),
            "today's opening, not yesterday's"
        );
        w.advance_to(at(8, 1, 0, 0));
        w.tick();
        assert!(w.store.win.as_ref().unwrap().level.active);
        pull_claim_read(&mut w);
        w.advance_to(at(8, 2, 0, 0));
        w.tick();
        assert!(w.fire().is_some(), "the opening's call still runs");
        assert!(
            !w.store.win.as_ref().unwrap().level.active,
            "closed, though the closing's callback is not fired"
        );
        let g = w.cur_gen();
        w.client(Command::Put {
            r#gen: Some(g),
            spec: call_spec(180),
        });
        w.intake_all();
        assert!(w.store.win.is_none(), "retired");
    }

    /// TIMER-18 with a publish pending: the holder pauses after its allocation write and
    /// before the publish; the successor starts and the fire is cancelled; the former
    /// holder resumes and publishes the old fire. Its claim is refused, nothing starts,
    /// and the former holder's next write is fenced.
    #[test]
    fn a_paused_holder_publishes_late_after_takeover_and_is_refused() {
        let mut w = due();
        assert_eq!(
            w.run_cut(Who::Current, &Event::Tick, Some(Cut::Pause(1))),
            Run::Paused
        );
        assert!(w.stream.is_empty(), "paused before its publish");
        let g = w.cur_gen();
        w.start(false);
        let c = w.client(Command::Cancel { r#gen: g });
        w.intake_all();
        assert_eq!(w.answer(&c), Some(Answer::Accepted { r#gen: g }));
        assert_eq!(w.outcomes.get(&(g, 1)), Some(&Status::Superseded));
        // The successor's republished copy: refused and acknowledged.
        assert!(w.reg_pull());
        w.reg_claim(0);
        w.intake_all();
        w.reg_read(0);
        assert!(w.stream.is_empty());
        assert_eq!(w.stale_resume(), Run::Fenced);
        assert_eq!((w.late_publishes, w.refused_writes), (1, 1));
        assert_eq!(w.stream.len(), 1, "the old fire is delivered late");
        assert!(w.reg_pull());
        w.reg_claim(0);
        w.intake_all();
        w.reg_read(0);
        assert!(w.actions.is_empty(), "its claim is refused");
        w.drain();
        w.check_final();
    }

    /// A stop between a one-shot's `missed` write and its alert: the restart raises it
    /// again, with the incident's stable id.
    #[test]
    fn a_missed_one_shot_is_alerted_again_after_a_stop() {
        let at = T0 + 100;
        let mut w = World::new(Spec {
            schedule: Schedule::At { at },
            ..call_spec(0)
        });
        w.advance_to(at);
        w.tick();
        let na = w.fire().unwrap().not_after;
        w.advance_to(na + 1);
        let effects = step(&w.store, &w.env(), &Event::Tick);
        let k = effects
            .iter()
            .position(|e| matches!(e, Effect::Alert(Alert::Missed { .. })))
            .expect("an alert");
        w.run(Who::Current, &Event::Tick, Some(k));
        assert_eq!(
            entry(&w, 1).status,
            Status::Missed,
            "the outcome is durable"
        );
        assert!(w.alerts.is_empty(), "the alert went with the stop");
        w.start(false);
        let g = w.cur_gen();
        let alert = Alert::Missed { r#gen: g, seq: 1 };
        assert_eq!(w.alerts, vec![alert.clone()]);
        assert_eq!(
            alert.id(OWNER, NAME),
            format!("timer.{OWNER}.{NAME}.missed.g{g}.1")
        );
    }

    // ---- review r5 on #816, second round ------------------------------------------------------

    fn fail() -> Report {
        Report {
            outcome: Outcome::Fail,
            exit: Some(1),
            ms: 5,
            detail: "gate failed".into(),
        }
    }

    fn deferred() -> Report {
        Report {
            outcome: Outcome::Deferred,
            exit: Some(0),
            ms: 5,
            detail: "deferred".into(),
        }
    }

    /// One scheduled call of an `after` timer, from its slot to its reported result.
    fn run_once(w: &mut World, report: Report) {
        let next = w.st().next.expect("armed");
        w.advance_to(next);
        w.tick();
        pull_claim_read(w);
        let i = w.regs.len() - 1;
        w.reg_finish(i, report);
        w.intake_all();
        w.reg_read(i);
    }

    /// TIMER-18 across a bucket made again: the holder pauses before its edit's effects,
    /// the bucket is recreated with another identity and reaches the same stream
    /// sequence; the former holder's `def` write is refused, not installed in the new
    /// bucket.
    #[test]
    fn a_paused_holder_is_fenced_by_a_recreated_bucket_at_the_same_sequence() {
        let mut w = World::new(call_spec(180));
        let g = w.cur_gen();
        w.client(Command::Put {
            r#gen: Some(g),
            spec: call_spec(240),
        });
        let r = w.intake[0].clone();
        assert_eq!(
            w.run_cut(Who::Current, &Event::Request(r), Some(Cut::Pause(0))),
            Run::Paused
        );
        let chain = w.stale.as_ref().unwrap().chain;
        // The new bucket: another identity, its own writes up to the same sequence.
        w.store = View {
            created: CREATED + 1_493_083,
            seq: chain,
            ..View::default()
        };
        w.intake.clear();
        assert_eq!(w.stale_resume(), Run::Fenced);
        assert_eq!(w.refused_writes, 1);
        assert!(
            w.store.def.is_none() && w.store.st.is_none(),
            "nothing installed"
        );
    }

    /// A stop right after `def`, then a restart stopped after each of its effects: the
    /// result `accepted` is never readable before the armed `st` (the sim checks this on
    /// every write); the full restart answers it.
    #[test]
    fn a_registration_is_answered_only_after_its_armed_st() {
        let mut base = World::bare(CREATED);
        let k = base.client(Command::Put {
            r#gen: None,
            spec: call_spec(180),
        });
        base.intake(Some(1));
        assert!(base.store.def.is_some() && base.store.st.is_none());
        base.intake.clear();
        let ev = Event::Start { stream_lost: false };
        let n = base.effects_of(Who::Current, &ev);
        for stop in 0..=n {
            let mut w = base.clone();
            w.acquire_lease();
            w.run(Who::Current, &ev, Some(stop));
            if w.answer(&k).is_some() {
                assert!(w.store.st.as_ref().is_some_and(armed), "stop {stop}");
            }
            w.start(false);
            assert_eq!(w.answer(&k), Some(Answer::Accepted { r#gen: w.cur_gen() }));
        }
    }

    /// Pause at T; the T+3601 tick purges its result; the original signed request
    /// replayed is `expired`, not answered afresh from its kept marker.
    #[test]
    fn a_command_replayed_after_its_result_was_purged_is_expired() {
        let mut w = World::new(call_spec(180));
        let g = w.cur_gen();
        let until = w.now + 7200;
        let pa = w.client(Command::Pause { r#gen: g, until });
        let ra = w.intake[0].clone();
        w.intake_all();
        assert_eq!(w.answer(&pa), Some(Answer::Paused));
        let t = w.now;
        w.advance_to(t + RESULT_KEEP + 1);
        w.tick();
        assert!(w.answer(&pa).is_none(), "purged");
        w.intake.push(ra);
        w.intake_all();
        assert_eq!(w.answer(&pa), Some(Answer::Refused(Refusal::Expired)));
    }

    /// A manual fire queued behind a claimed call with a two-hour run limit; its `queued`
    /// result is purged after an hour; when the call ends the queued fire goes, and its
    /// result is not written again: the marker keeps its first answer and its age.
    #[test]
    fn a_queued_fire_keeps_its_answer_and_age() {
        let spec = Spec {
            max_run: 7200,
            ..call_spec(180)
        };
        let mut w = World::new(spec);
        run_once(&mut w, ok());
        let next = w.st().next.unwrap();
        w.advance_to(next);
        w.tick();
        pull_claim_read(&mut w);
        let g = w.cur_gen();
        let q = w.client(Command::Fire { r#gen: g });
        w.intake_all();
        assert_eq!(w.answer(&q), Some(Answer::Queued));
        let queued_at = w.now;
        w.advance_to(queued_at + RESULT_KEEP + 1);
        w.tick();
        assert!(w.answer(&q).is_none(), "purged");
        w.reg_finish(0, ok());
        w.intake_all();
        let f = w.fire().expect("the queued fire");
        assert!(!f.scheduled);
        assert!(w.answer(&q).is_none(), "no second result");
        let m = w.st().request.clone().unwrap();
        assert_eq!((m.key, m.answer, m.at), (q, Answer::Queued, queued_at));
    }

    /// `fire` A queued while note A awaits its acknowledgement; an edit into call B is
    /// `busy` until A's queued fire has gone, as a note of A; B's first call starts at its
    /// own slot, not from A's request.
    #[test]
    fn a_queued_fire_stays_with_the_generation_it_named() {
        let mut w = note_world(
            NoteTarget::Seat("controller".into()),
            Schedule::After {
                period: 600,
                first: 30,
            },
        );
        let ga = w.cur_gen();
        let next = w.st().next.unwrap();
        w.advance_to(next);
        w.tick();
        assert_eq!(w.st().phase, Phase::Firing);
        let q = w.client(Command::Fire { r#gen: ga });
        let edit = w.client(Command::Put {
            r#gen: Some(ga),
            spec: call_spec(180),
        });
        w.intake_all();
        assert_eq!(w.answer(&q), Some(Answer::Queued));
        assert_eq!(w.answer(&edit), Some(Answer::Refused(Refusal::Busy)));
        w.ack_notes();
        let f = w.fire().expect("A's queued fire").clone();
        assert!(!f.scheduled && f.recipients == vec!["controller".to_string()]);
        w.ack_notes();
        assert_eq!(entry(&w, 2).status, Status::Published);
        assert_eq!(entry(&w, 2).r#gen, ga);
        let edit = w.client(Command::Put {
            r#gen: Some(ga),
            spec: call_spec(180),
        });
        w.intake_all();
        assert!(matches!(w.answer(&edit), Some(Answer::Accepted { .. })));
        w.tick();
        assert!(
            w.stream.is_empty() && w.fire().is_none(),
            "B waits for its slot"
        );
        w.drain();
        w.check_final();
        assert!(w.actions.iter().all(|a| a.0 != ga), "no call of A's");
    }

    /// A finished one-shot's queued fire completes: after a pause that ends, and across
    /// its 24 h, also when the generator stopped after the completion's write and is
    /// restarted after the 24 h; the listing ends once the queued call is settled.
    #[test]
    fn a_finished_one_shots_queued_fire_completes_across_pause_and_retention() {
        for trace in ["pause", "restart"] {
            let at = T0 + 100;
            let mut w = World::new(Spec {
                schedule: Schedule::At { at },
                ..call_spec(0)
            });
            w.advance_to(at);
            w.tick();
            pull_claim_read(&mut w);
            let g = w.cur_gen();
            let q = w.client(Command::Fire { r#gen: g });
            w.intake_all();
            assert_eq!(w.answer(&q), Some(Answer::Queued));
            if trace == "pause" {
                let until = w.now + 50;
                w.client(Command::Pause { r#gen: g, until });
                w.intake_all();
                w.reg_finish(0, ok());
                w.intake_all();
                w.reg_read(0);
                assert!(matches!(w.st().life, Life::Finished { .. }));
                assert!(w.fire().is_none(), "paused");
                w.advance_to(until);
                w.tick();
            } else {
                w.reg_finish(0, ok());
                w.intake(Some(1));
                assert!(matches!(w.st().life, Life::Finished { .. }));
                w.advance_to(w.now + FINISHED_KEEP + 10);
                w.start(false);
                w.intake_all();
                w.reg_read(0);
            }
            let f = w
                .fire()
                .unwrap_or_else(|| panic!("{trace}: the queued call"));
            assert!(!f.scheduled && f.seq == 2, "{trace}");
            assert!(
                w.store.st.is_some(),
                "{trace}: listed while its work is pending"
            );
            pull_claim_read(&mut w);
            assert_eq!(w.actions.len(), 2, "{trace}: admitted and started");
            w.reg_finish(0, ok());
            w.intake_all();
            w.reg_read(0);
            assert_eq!(entry(&w, 2).status, Status::Ok, "{trace}");
            let Life::Finished { at: fin } = w.st().life else {
                panic!("finished");
            };
            w.advance_to(w.now.max(fin + FINISHED_KEEP));
            w.tick();
            assert!(
                w.store.st.is_none(),
                "{trace}: removed once nothing is pending"
            );
            w.check_final();
        }
    }

    /// Three failures, a success, three failures: two `failing` incidents with distinct
    /// ids, each named by the fire that began its run. A stop after the third failure's
    /// write loses its alert; the restart raises it again with the same id.
    #[test]
    fn each_failing_incident_has_its_own_id_and_survives_a_stop() {
        let mut w = World::new(call_spec(180));
        for _ in 0..3 {
            run_once(&mut w, fail());
        }
        run_once(&mut w, ok());
        for _ in 0..2 {
            run_once(&mut w, fail());
        }
        // The third failure of the second run, stopped after its write.
        let next = w.st().next.unwrap();
        w.advance_to(next);
        w.tick();
        pull_claim_read(&mut w);
        w.reg_finish(0, fail());
        w.intake(Some(1));
        assert_eq!(w.st().fails, FAILING_AFTER);
        let ids: Vec<String> = w.alerts.iter().map(|a| a.id(OWNER, NAME)).collect();
        assert_eq!(ids.len(), 1, "the second alert went with the stop: {ids:?}");
        w.start(false);
        let g = w.cur_gen();
        let ids: Vec<String> = w.alerts.iter().map(|a| a.id(OWNER, NAME)).collect();
        assert_eq!(
            ids,
            vec![
                format!("timer.{OWNER}.{NAME}.failing.g{g}.1"),
                format!("timer.{OWNER}.{NAME}.failing.g{g}.5"),
            ]
        );
    }

    /// Review r5 on #816 (delayed receipt): a write after the bucket is recreated between
    /// events is refused until the holder reacquires its lease on the new bucket.
    #[test]
    fn a_write_after_the_bucket_is_recreated_between_events_is_fenced_until_lease_reacquired() {
        let mut w = World::new(call_spec(180));
        let chain = w.store.seq;
        // Recreate the bucket between events, reaching the same sequence without `start`.
        w.store = View {
            created: CREATED + 1_493_083,
            seq: chain,
            ..View::default()
        };
        let k = w.client(Command::Put {
            r#gen: None,
            spec: call_spec(240),
        });
        assert_eq!(w.intake(None), Run::Fenced);
        assert_eq!(w.refused_writes, 1);
        assert!(!w.gen_up && w.lease.is_none());
        assert!(w.store.def.is_none() && w.store.st.is_none());
        // Reacquiring the lease on the recreated bucket lets the queued request proceed.
        assert_eq!(w.start(true), Run::Done);
        w.intake_all();
        assert_eq!(w.answer(&k), Some(Answer::Accepted { r#gen: w.cur_gen() }));
        assert!(w.store.def.is_some() && w.store.st.is_some());

        // Same for a tick against a recreated bucket that already holds a due timer.
        let mut armed_view = w.store.clone();
        let due_at = armed_view.st.as_ref().unwrap().next.unwrap();
        armed_view.created = CREATED + 2_000_000;
        w.store = armed_view;
        w.advance_to(due_at);
        assert_eq!(w.tick(), Run::Fenced);
        assert_eq!(w.refused_writes, 2);
        assert!(!w.gen_up && w.lease.is_none());
        assert!(w.fire().is_none(), "no fire allocated without a lease");
        assert_eq!(w.start(true), Run::Done);
        assert_eq!(w.tick(), Run::Done);
        assert!(w.fire().is_some());

        // Bucket recreated as B at sequence n - 1 between events, then the old holder
        // (still bound to (A, n)) starts a Put and pauses at Cut::Pause(0), where the
        // successor epoch moves B to n: stale_resume still carries (A, n) and is fenced.
        let mut w = World::new(call_spec(180));
        let n = w.store.seq;
        w.store = View {
            created: CREATED + 3_000_000,
            seq: n - 1,
            ..View::default()
        };
        let k = w.client(Command::Put {
            r#gen: None,
            spec: call_spec(240),
        });
        let r = w.intake[0].clone();
        assert_eq!(
            w.run_cut(
                Who::Current,
                &Event::Request(r.clone()),
                Some(Cut::Pause(0))
            ),
            Run::Paused
        );
        assert_eq!(w.store.seq, n);
        assert_eq!(w.stale_resume(), Run::Fenced);
        assert_eq!(w.refused_writes, 1);
        assert!(
            w.store.def.is_none() && w.store.st.is_none() && w.answer(&k).is_none(),
            "nothing landed from stale_resume"
        );

        // Same ordering through the other stale execution path (`takeover` + `Who::Stale`).
        let mut w = World::new(call_spec(180));
        let n = w.store.seq;
        w.store = View {
            created: CREATED + 4_000_000,
            seq: n - 1,
            ..View::default()
        };
        let k = w.client(Command::Put {
            r#gen: None,
            spec: call_spec(240),
        });
        let r = w.intake[0].clone();
        w.takeover();
        assert_eq!(w.store.seq, n);
        assert_eq!(w.run(Who::Stale, &Event::Request(r), None), Run::Fenced);
        assert_eq!(w.refused_writes, 1);
        assert!(
            w.store.def.is_none() && w.store.st.is_none() && w.answer(&k).is_none(),
            "nothing landed from Who::Stale"
        );
    }

    /// Review r5 on #816 (delayed receipt): a `deferred` outcome clears an active failure
    /// streak so only consecutive `fail` / `timeout` runs raise `failing` or back off.
    #[test]
    fn a_deferred_outcome_clears_a_failure_streak() {
        let after_spec = Spec {
            schedule: Schedule::After {
                period: 180,
                first: 30,
            },
            ..call_spec(0)
        };
        let mut w = World::new(after_spec);
        run_once(&mut w, fail());
        run_once(&mut w, fail());
        assert_eq!(w.st().fails, 2);
        assert_eq!(w.st().fails_since, Some((w.cur_gen(), 1)));

        run_once(&mut w, deferred());
        assert_eq!(entry(&w, 3).status, Status::Deferred);
        assert_eq!(w.st().fails, 0);
        assert_eq!(w.st().fails_since, None);
        // `after` uses the normal period (no failure backoff) after a `deferred` outcome.
        assert_eq!(w.st().next, Some(w.now + 180));
        assert!(w.alerts.is_empty());

        // One failure after `deferred` starts a fresh streak of 1, not 3 (`failing`).
        run_once(&mut w, fail());
        let g = w.cur_gen();
        assert_eq!(w.st().fails, 1);
        assert_eq!(w.st().fails_since, Some((g, 4)));
        assert!(w.alerts.is_empty());

        // Reach `failing` (seq 4, 5, 6), then clear the streak with `deferred`.
        run_once(&mut w, fail());
        run_once(&mut w, fail());
        assert_eq!(w.st().fails, FAILING_AFTER);
        assert_eq!(w.alerts.len(), 1);
        run_once(&mut w, deferred());
        assert_eq!(w.st().fails, 0);
        assert_eq!(w.st().fails_since, None);

        // Restarting after `deferred` must not re-emit the cleared `failing` alert.
        w.gen_up = false;
        w.lease = None;
        w.start(false);
        assert_eq!(w.alerts.len(), 1);

        // A later streak of three failures raises a distinct `failing` incident (seq 8).
        for _ in 0..3 {
            run_once(&mut w, fail());
        }
        let ids: Vec<String> = w.alerts.iter().map(|a| a.id(OWNER, NAME)).collect();
        assert_eq!(
            ids,
            vec![
                format!("timer.{OWNER}.{NAME}.failing.g{g}.4"),
                format!("timer.{OWNER}.{NAME}.failing.g{g}.8"),
            ]
        );
    }
}
