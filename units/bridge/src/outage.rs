//! The hub as the seat loop has it for its control seats. A call that the hub
//! does not answer is made again while the seats are served. A short
//! outage never drops a finished turn, a delivery or an admission.
//!
//! Work that has its own answer to a failure keeps the hub itself
//! ([`Bus::direct`]): a worker's seat, a turn's relay, a chore, a replay.
use super::*;
use kit::{
    Answer, Clock, Deliveries, HubError, Place,
    hub::{
        Acker, EventStep, KeyPart, NoteInbox, Result, Revisions, Seat, SendReceipt, StreamState,
    },
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::watch;

/// The loop and the renewals wait independently. A slow step is never
/// restarted halfway through a delivery or an admission.
pub(super) struct Step(Arc<Mutex<&'static str>>);

impl Step {
    pub fn new(link: &Link) -> Self {
        let step = Self(link.phase.clone());
        step.at("waiting for an event");
        step
    }

    pub fn at(&self, phase: &'static str) {
        *self.0.lock().unwrap() = phase;
    }

    pub async fn run<T>(
        &self,
        link: &Link,
        step: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let clock = link.hub.clock();
        let phase = || *self.0.lock().unwrap();
        let half = clock.now() + activity::GAP / 2;
        let watch = async {
            clock.until(half).await;
            let waiting = phase();
            tracing::warn!(step = waiting, "seat loop step has taken half a lease");
            std::future::pending::<()>().await;
        };
        tokio::select! {
            biased;
            why = link.ended() => {
                tracing::error!(step = phase(), %why, "seat loop interrupted");
                Err(why.into())
            }
            () = watch => unreachable!(),
            done = step => {
                if clock.now() >= half {
                    tracing::info!(step = phase(), "slow seat loop step ended");
                }
                done
            }
        }
    }
}

#[derive(Clone, Debug)]
enum SeatLoop {
    /// Nothing is held yet: a failure ends the start, and the process with it.
    Starts,
    Serves,
    Over(HubError),
}

#[derive(Clone)]
pub(super) struct Link {
    hub: Arc<dyn Hub>,
    shown: tuning::Shown,
    /// What the loop knows of the logins, for an admission.
    logins: accounts::Shown,
    seats: Arc<watch::Sender<SeatLoop>>,
    /// Set by a stop: no call is made again from then on, unless a turn runs.
    stopping: Arc<watch::Sender<bool>>,
    /// The seat loop has a turn. A stop lets it end, so its seat outlives an outage.
    runs: Arc<AtomicBool>,
    renewing: Arc<watch::Sender<usize>>,
    phase: Arc<Mutex<&'static str>>,
    /// Set by the second stop, which waits for no turn.
    cut: Arc<watch::Sender<bool>>,
    /// A call was given up for a stop, of the seat loop or in [`Link::beside`] of the service.
    gave_up: Arc<AtomicBool>,
    /// Why the call that waits now was not answered: of the seat loop, or in
    /// [`Link::beside`] of the service.
    fault: Arc<Mutex<Option<HubError>>>,
    /// The service is a standby's, which takes no request but health.
    standby: bool,
    /// How many turns wait to start their command, for each [`Lack`].
    no_room: Arc<[AtomicUsize; 3]>,
}

/// What a turn's command found used up as it was to start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Lack {
    /// `EMFILE`: this process has as many open files as it may.
    Files,
    /// `ENFILE`: the whole host has.
    HostFiles,
    /// `EAGAIN`: no process can be made.
    Processes,
}

impl Lack {
    const ALL: [Self; 3] = [Self::Files, Self::HostFiles, Self::Processes];

    pub fn of(code: i32) -> Option<Self> {
        match code {
            libc::EMFILE => Some(Self::Files),
            libc::ENFILE => Some(Self::HostFiles),
            libc::EAGAIN => Some(Self::Processes),
            _ => None,
        }
    }

    /// The limit that is reached. It opens no file: there may be none left.
    fn limit(self) -> String {
        match self {
            Self::Files => match kit::nofile::in_force() {
                Ok(limit) if limit != libc::RLIM_INFINITY => {
                    format!("the bridge's limit of {limit} open files is reached")
                }
                _ => "the bridge's limit on open files is reached".into(),
            },
            Self::HostFiles => {
                let setting = if cfg!(target_os = "macos") {
                    "kern.maxfiles"
                } else {
                    "fs.file-max"
                };
                format!("the host's limit on open files ({setting}) is reached")
            }
            Self::Processes => "the limit on processes is reached".into(),
        }
    }
}

/// Held by a turn while its command waits for what it lacks.
pub(super) struct NoRoom {
    turns: Arc<[AtomicUsize; 3]>,
    pub lack: Lack,
}

impl Drop for NoRoom {
    fn drop(&mut self) {
        self.turns[self.lack as usize].fetch_sub(1, Ordering::Relaxed);
    }
}

/// Whether the hub did not answer, so that nothing is known against the call.
pub(super) fn away(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<HubError>(),
        Some(HubError::Unreachable { .. })
    )
}

impl Bus {
    pub(super) fn limits(&self) -> tuning::Limits {
        self.link
            .as_ref()
            .map_or_else(tuning::Limits::default, |link| link.shown.limits())
    }

    /// The same bus, whose calls wait an outage out.
    pub fn waiting(&self) -> Self {
        let mut bus = self.clone();
        if let Some(link) = &self.link {
            bus.hub = Arc::new(link.clone());
        }
        bus
    }

    /// Whether this bridge was told to stop. The loop can still be at a step then, and no
    /// turn starts in what is left of it.
    pub fn stopping(&self) -> bool {
        let stops = |link: &Link| *link.stopping.borrow();
        self.link.as_ref().is_some_and(stops)
    }

    /// The same bus, whose calls fail where the hub does not answer.
    pub fn direct(&self) -> Self {
        let mut bus = self.clone();
        if let Some(link) = &self.link {
            bus.hub = link.hub.clone();
        }
        bus
    }
}

/// Held by the task of the seat loop: however the task ends, the loop is over.
pub(super) struct Serving(Link);

impl Serving {
    /// The hub's own failure stays what it is, for the exit code of the process.
    pub fn failed(&self, error: anyhow::Error) {
        self.0.over(match error.downcast::<HubError>() {
            Ok(why) => why,
            Err(error) => HubError::Invalid(format!("seat loop stopped: {error:#}")),
        });
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.over(HubError::Invalid("seat loop stopped".into()));
    }
}

impl Link {
    pub fn new(hub: Arc<dyn Hub>, shown: tuning::Shown) -> Self {
        Self {
            hub,
            shown,
            logins: Default::default(),
            seats: Arc::new(watch::Sender::new(SeatLoop::Starts)),
            stopping: Arc::new(watch::Sender::new(false)),
            runs: Default::default(),
            renewing: Default::default(),
            phase: Arc::new(Mutex::new("starting")),
            cut: Default::default(),
            gave_up: Default::default(),
            fault: Default::default(),
            standby: false,
            no_room: Default::default(),
        }
    }

    pub fn no_room(&self, lack: Lack) -> NoRoom {
        self.no_room[lack as usize].fetch_add(1, Ordering::Relaxed);
        NoRoom {
            turns: self.no_room.clone(),
            lack,
        }
    }

    /// What health says while turns wait to start: how many, and for which limit.
    pub fn room_check(&self) -> Option<kit::Check> {
        let waits = Lack::ALL.into_iter().filter_map(|lack| {
            let turns = self.no_room[lack as usize].load(Ordering::Relaxed);
            (turns > 0).then(|| format!("{turns} turn(s) wait to start: {}", lack.limit()))
        });
        let waits: Vec<_> = waits.collect();
        (!waits.is_empty()).then(|| {
            kit::Check::warn(
                "starts",
                waits.join("; "),
                "raise that limit, or place fewer workers here",
            )
        })
    }

    pub fn logins(&self) -> &accounts::Shown {
        &self.logins
    }

    /// The link of a standby: no seat loop is behind it, so no call waits.
    pub fn standby(self) -> Self {
        Self {
            standby: true,
            ..self
        }
    }

    /// The same link for the service, whose calls wait beside the loop's: why
    /// one of them does is not why the loop's refresh is overdue.
    pub fn beside(&self) -> Self {
        Self {
            fault: Default::default(),
            gave_up: Default::default(),
            ..self.clone()
        }
    }

    pub fn for_renewal(&self) -> Self {
        Self {
            fault: Default::default(),
            ..self.clone()
        }
    }

    pub fn serving(&self) -> Serving {
        Serving(self.clone())
    }

    /// The loop is to end for a stop, which an outage must not hold up where no turn runs.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    /// Return once this bridge was told to stop.
    pub async fn stopped(&self) {
        let mut stopping = self.stopping.subscribe();
        // The sender lives as long as `self`, so the wait ends only at the stop.
        let _ = stopping.wait_for(|stops| *stops).await;
    }

    /// The loop is to end now, whatever runs.
    pub fn cut(&self) {
        self.cut.send_replace(true);
    }

    /// A second signal interrupts even a call that never returns an error.
    pub async fn forced(&self) {
        let mut cut = self.cut.subscribe();
        let _ = cut.wait_for(|cut| *cut).await;
    }

    /// Whether the seat loop has a turn.
    pub fn runs(&self, turn: bool) {
        self.runs.store(turn, Ordering::Relaxed);
    }

    /// Whether the seat loop ended by `why` as a stop did not wait for the hub. That is the
    /// end that was asked for, and no failure.
    pub fn stopped_by(&self, why: &HubError) -> bool {
        self.gave_up.load(Ordering::Relaxed) && matches!(why, HubError::Unreachable { .. })
    }

    fn gives_up(&self) -> bool {
        let set = |flag: &AtomicBool| flag.load(Ordering::Relaxed);
        *self.cut.borrow() || (*self.stopping.borrow() && !set(&self.runs))
    }

    /// From here on seats are held, and an outage is waited out.
    pub fn serves(&self) {
        self.seats.send_if_modified(|state| {
            if matches!(state, SeatLoop::Starts) {
                *state = SeatLoop::Serves;
                true
            } else {
                false
            }
        });
    }

    /// The loop has ended. The first reason stands.
    pub fn over(&self, why: HubError) {
        self.seats.send_if_modified(|seats| {
            let first = !matches!(seats, SeatLoop::Over(_));
            if first {
                *seats = SeatLoop::Over(why);
            }
            first
        });
    }

    pub fn renewals(&self) -> &watch::Sender<usize> {
        &self.renewing
    }

    /// Only a late renewal can end the loop. Check for a running turn
    /// at the ordinary deadline, including a turn admitted during the wait.
    pub async fn renewal<T>(
        &self,
        name: &str,
        last: Time,
        write: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let clock = self.hub.clock();
        let by = last + activity::GAP - tuning::beat();
        let deadline = async {
            clock.until(last + activity::GAP / 2).await;
            let step = *self.phase.lock().unwrap();
            tracing::warn!(seat = name, step, "waiting for seat renewal at half lease");
            clock.until(by).await;
            if self.runs.load(Ordering::Relaxed) {
                clock.until(by + activity::GAP).await;
            }
            let step = *self.phase.lock().unwrap();
            tracing::error!(seat = name, step, "seat lease refresh overdue");
            self.overdue()
        };
        tokio::select! {
            biased;
            why = deadline => Err(why.into()),
            result = write => {
                if clock.now() - last >= activity::GAP / 2 {
                    let step = *self.phase.lock().unwrap();
                    tracing::info!(seat = name, step, "slow seat renewal ended");
                }
                result
            }
        }
    }

    /// Why the seats were not refreshed in time.
    pub fn overdue(&self) -> HubError {
        const WHY: &str = "seat lease refresh overdue";
        match self.fault.lock().unwrap().clone() {
            Some(HubError::Unreachable { url, reason }) => HubError::Unreachable {
                url,
                reason: format!("{WHY}: {reason}"),
            },
            _ => HubError::Invalid(WHY.into()),
        }
    }

    /// Waits for the end of the seat loop, and gives its reason.
    pub async fn ended(&self) -> HubError {
        let mut seats = self.seats.subscribe();
        // The sender lives as long as `self`, so the wait ends only at the end.
        let over = seats.wait_for(|s| matches!(s, SeatLoop::Over(_))).await;
        match over.as_deref() {
            Ok(SeatLoop::Over(why)) => why.clone(),
            _ => HubError::Invalid("seat loop stopped".into()),
        }
    }

    async fn held_inbox<F: Future<Output = Result<NoteInbox>>>(
        &self,
        durable: &str,
        mut open: impl FnMut() -> F,
    ) -> Result<NoteInbox> {
        let mut inbox = self.wait(durable, |_| open()).await?;
        let link = self.clone();
        inbox.deliveries = inbox
            .deliveries
            .map(move |d| d.map(|d| link.held(d)))
            .boxed();
        Ok(inbox)
    }

    /// Make `call` until the hub answers it. `call` is told whether an earlier
    /// try may have been done though its answer was lost.
    async fn wait<T, F>(&self, what: &str, mut call: impl FnMut(bool) -> F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        let mut again = false;
        loop {
            let error = match call(again).await {
                Err(e @ HubError::Unreachable { .. })
                    if matches!(*self.seats.borrow(), SeatLoop::Serves) =>
                {
                    if self.gives_up() {
                        self.gave_up.store(true, Ordering::Relaxed);
                        return Err(e);
                    }
                    e
                }
                answered => {
                    if again {
                        *self.fault.lock().unwrap() = None;
                        tracing::info!("{what}: the hub answers again");
                    }
                    return answered;
                }
            };
            if !again {
                tracing::warn!("{what} waits for the hub: {error}");
            }
            again = true;
            *self.fault.lock().unwrap() = Some(error.clone());
            let clock = self.hub.clock();
            let next = clock.now() + self.shown.tuning().hub_retry();
            tokio::select! {
                () = clock.until(next) => {}
                _ = self.ended() => return Err(error),
            }
        }
    }

    /// One guarded write. Where an earlier try of it was done after all, the
    /// document has this very value past `at`, and that is its answer.
    async fn write(&self, name: &str, value: Value, at: Option<Revision>) -> Result<Revision> {
        let value = &value;
        self.wait(name, |again| async move {
            let written = match at {
                None => self.hub.doc_create(name, value.clone()).await,
                Some(at) => self.hub.doc_update(name, value.clone(), at).await,
            };
            match written {
                Err(lost @ HubError::Conflict { .. }) if again => {
                    match self.hub.doc_get(name).await? {
                        Some(live) if Some(live.revision) > at && live.value == *value => {
                            Ok(live.revision)
                        }
                        _ => Err(lost),
                    }
                }
                written => written,
            }
        })
        .await
    }

    fn held(&self, d: Delivery) -> Delivery {
        let (subject, message, delivered) = (d.subject.clone(), d.message.clone(), d.delivered);
        let acker = Held {
            link: self.clone(),
            what: format!("the settlement of {}", d.place()),
            acker: d.into_acker(),
        };
        Delivery::new(subject, message, delivered, Box::new(acker))
    }
}

/// A delivery whose settlement waits an outage out. Dropped, it comes again.
struct Held {
    link: Link,
    what: String,
    acker: Box<dyn Acker>,
}

#[async_trait::async_trait]
impl Acker for Held {
    async fn ack(&self) -> Result<()> {
        self.link.wait(&self.what, |_| self.acker.ack()).await
    }
    async fn nak(&self, delay: std::time::Duration) -> Result<()> {
        self.link.wait(&self.what, |_| self.acker.nak(delay)).await
    }
    async fn term(&self) -> Result<()> {
        self.link.wait(&self.what, |_| self.acker.term()).await
    }
    async fn in_progress(&self) -> Result<()> {
        self.link
            .wait(&self.what, |_| self.acker.in_progress())
            .await
    }
    fn superseded(self: Box<Self>) {
        self.acker.superseded();
    }
}

#[async_trait::async_trait]
impl Hub for Link {
    fn identity(&self) -> &str {
        self.hub.identity()
    }
    fn host(&self) -> Option<&str> {
        self.hub.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }

    async fn publish(&self, mut event: Draft) -> Result<SendReceipt> {
        // One id for every try, so that the hub keeps one of them.
        event.id.get_or_insert_with(new_id);
        let event = &event;
        self.wait(&event.kind, |_| self.hub.publish(event.clone()))
            .await
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.wait(&request.env.kind, |_| self.hub.pass(request, host))
            .await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        let body = &body;
        self.wait(&request.env.kind, |_| {
            self.hub.answer(request, body.clone())
        })
        .await
    }
    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        let body = &body;
        self.wait(&request.env.kind, |_| {
            self.hub.answer_once(request, body.clone())
        })
        .await
    }

    /// The service reads its requests here. They end with the seat loop, in
    /// its error, so that the service and the process do.
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        let mut requests = self.hub.requests(unit).await?;
        if self.standby {
            requests = standby::health_alone(requests, self.shown.tuning().return_after());
        }
        let read = (requests, self.clone());
        Ok(
            futures::stream::unfold(read, |(mut requests, link)| async move {
                let next = tokio::select! {
                    biased;
                    why = link.ended() => Err(why),
                    next = requests.next() => next?,
                };
                Some((next, (requests, link)))
            })
            .boxed(),
        )
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        let inbox = self
            .wait(durable, |_| self.hub.consume(durable, filters))
            .await?;
        let link = self.clone();
        Ok(inbox.map(move |d| d.map(|d| link.held(d))).boxed())
    }

    async fn control_inbox(&self, durable: &str, name: &str) -> Result<NoteInbox> {
        self.held_inbox(durable, || self.hub.control_inbox(durable, name))
            .await
    }

    async fn events_tail(&self) -> Result<Place> {
        self.wait("events", |_| self.hub.events_tail()).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.wait(id, |_| self.hub.fetch(id)).await
    }
    async fn expiring_control_inbox(
        &self,
        durable: &str,
        name: &str,
        idle: std::time::Duration,
    ) -> Result<NoteInbox> {
        self.held_inbox(durable, || {
            self.hub.expiring_control_inbox(durable, name, idle)
        })
        .await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.wait(durable, |_| self.hub.settled(identity, durable, place))
            .await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.wait(name, |_| self.hub.doc_get(name)).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.wait(name, |_| self.hub.doc_get_at(name, revision))
            .await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.write(name, value, None).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.write(name, value, Some(revision)).await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.wait(name, |_| self.hub.doc_watch(name)).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.wait(prefix, |_| self.hub.doc_keys(prefix)).await
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<KeyPart> {
        self.wait(prefix, |_| self.hub.doc_keys_from(prefix, from))
            .await
    }
    async fn doc_list(&self, prefix: &str, reads: usize) -> Result<Vec<Doc>> {
        self.wait(prefix, |_| self.hub.doc_list(prefix, reads))
            .await
    }

    // Not called for a control seat. A caller answers for a failure itself.
    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note(seat, note).await
    }
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note_to(seat, note).await
    }
    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        self.hub.request(request, until).await
    }
    async fn note_inbox(&self, durable: &str, seat: &Seat) -> Result<NoteInbox> {
        self.hub.note_inbox(durable, seat).await
    }
    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        self.hub.read_at(place).await
    }
    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        self.wait(of, |_| self.hub.stream_state(of)).await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<EventStep> {
        self.hub.event_next(filters, after, through).await
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.hub.doc_delete(name, revision).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_turn_admitted_after_the_warning_gets_the_extension() {
        let player = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let link = Link::new(player.connect("bridge.first"), Default::default());
        let clock = player.clock;
        let last = clock.now();
        let (send, receive) = oneshot::channel();
        let write = async { receive.await.map_err(Into::into) };
        let renewal = link.renewal("desk", last, write);
        tokio::pin!(renewal);
        assert!(futures::poll!(&mut renewal).is_pending());
        clock.advance(activity::GAP / 2);
        assert!(futures::poll!(&mut renewal).is_pending());
        link.runs(true);
        clock.advance(tuning::beat());
        assert!(futures::poll!(&mut renewal).is_pending());
        send.send(()).unwrap();
        renewal.await.unwrap();
    }

    struct Stub {
        inner: Arc<dyn Hub>,
        fail_answer_once: Mutex<usize>,
        fail_doc_keys_from: Mutex<usize>,
        answer_once_calls: AtomicUsize,
        doc_keys_from_calls: Mutex<Vec<(String, Option<String>)>>,
    }

    impl Stub {
        fn new(inner: Arc<dyn Hub>, fail_answer_once: usize, fail_doc_keys_from: usize) -> Self {
            Self {
                inner,
                fail_answer_once: Mutex::new(fail_answer_once),
                fail_doc_keys_from: Mutex::new(fail_doc_keys_from),
                answer_once_calls: AtomicUsize::new(0),
                doc_keys_from_calls: Mutex::new(Vec::new()),
            }
        }

        fn take_failure(left: &Mutex<usize>, what: &str) -> Result<()> {
            let mut left = left.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err(HubError::Unreachable {
                    url: "memory".into(),
                    reason: format!("{what}: away"),
                });
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl Hub for Stub {
        fn identity(&self) -> &str {
            self.inner.identity()
        }
        fn host(&self) -> Option<&str> {
            self.inner.host()
        }
        fn clock(&self) -> Arc<dyn Clock> {
            self.inner.clock()
        }
        async fn publish(&self, _: Draft) -> Result<SendReceipt> {
            unimplemented!()
        }
        async fn send_note(&self, _: &str, _: Draft) -> Result<SendReceipt> {
            unimplemented!()
        }
        async fn send_note_to(&self, _: &Seat, _: Draft) -> Result<SendReceipt> {
            unimplemented!()
        }
        async fn request(&self, _: Draft, _: Time) -> Result<Answer> {
            unimplemented!()
        }
        async fn requests(&self, unit: &str) -> Result<Deliveries> {
            self.inner.requests(unit).await
        }
        async fn pass(&self, _: &Message, _: &str) -> Result<SendReceipt> {
            unimplemented!()
        }
        async fn answer(&self, _: &Message, _: Value) -> Result<()> {
            panic!("answer must not be called")
        }
        async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
            self.answer_once_calls.fetch_add(1, Ordering::Relaxed);
            Self::take_failure(&self.fail_answer_once, &request.env.kind)?;
            self.inner.answer_once(request, body).await
        }
        async fn consume(&self, _: &str, _: &[String]) -> Result<Deliveries> {
            unimplemented!()
        }
        async fn fetch(&self, _: &str) -> Result<Option<Message>> {
            unimplemented!()
        }
        async fn settled(&self, _: &str, _: &str, _: &Place) -> Result<bool> {
            unimplemented!()
        }
        async fn doc_get(&self, _: &str) -> Result<Option<Doc>> {
            unimplemented!()
        }
        async fn doc_get_at(&self, _: &str, _: Revision) -> Result<Option<Doc>> {
            unimplemented!()
        }
        async fn doc_create(&self, _: &str, _: Value) -> Result<Revision> {
            unimplemented!()
        }
        async fn doc_update(&self, _: &str, _: Value, _: Revision) -> Result<Revision> {
            unimplemented!()
        }
        async fn doc_watch(&self, _: &str) -> Result<Revisions> {
            unimplemented!()
        }
        async fn doc_keys(&self, _: &str) -> Result<Vec<String>> {
            panic!("unpaged doc_keys must not be called")
        }
        async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<KeyPart> {
            self.doc_keys_from_calls
                .lock()
                .unwrap()
                .push((prefix.into(), from.map(str::to_owned)));
            Self::take_failure(&self.fail_doc_keys_from, prefix)?;
            Ok(KeyPart {
                names: vec![from.unwrap_or(prefix).into()],
                next: Some(format!("{prefix}next")),
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn answer_once_waits_out_an_outage_and_keeps_the_first_reply() {
        let (memory, clock) = kit::hub::memory::MemoryHub::scripted();
        let inner = Arc::new(memory.connect("bridge"));
        let mut requests = inner.requests("bridge").await.unwrap();
        let (mut env, body) = Draft::new("req.bridge.run", json!({}))
            .id("req-once")
            .stamp("operator", &clock);
        let subject = "_INBOX.operator.req-once".to_string();
        env.until = Some(clock.now() + chrono::Duration::minutes(1));
        env.reply = Some(subject.clone());
        let injected = Message {
            env,
            body,
            place: Place::new("REQ", 0),
        };
        memory.inject(&injected.env.kind, injected.encode());
        let delivery = requests.next().await.unwrap().unwrap();
        let request = delivery.message.as_ref().unwrap();

        let stub = Arc::new(Stub::new(inner, 1, 0));
        let link = Link::new(stub.clone(), Default::default());
        link.serves();

        let first = Reply::value(json!("first")).body(&request.env.id);
        let call = link.answer_once(request, first.clone());
        tokio::pin!(call);
        assert!(futures::poll!(&mut call).is_pending());
        assert_eq!(stub.answer_once_calls.load(Ordering::Relaxed), 1);

        clock.advance(tuning::Shown::default().tuning().hub_retry());
        call.await.unwrap();
        assert_eq!(stub.answer_once_calls.load(Ordering::Relaxed), 2);

        let second = Reply::value(json!("second")).body(&request.env.id);
        link.answer_once(request, second).await.unwrap();
        assert_eq!(memory.take_reply(&subject).unwrap().body, first);
        delivery.ack().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn doc_keys_from_forwards_paging_and_waits_out_an_outage() {
        let (memory, clock) = kit::hub::memory::MemoryHub::scripted();
        let inner = Arc::new(memory.connect("bridge.one"));
        let stub = Arc::new(Stub::new(inner, 0, 1));
        let link = Link::new(stub.clone(), Default::default());
        link.serves();

        let call = link.doc_keys_from("doc.demo.", Some("doc.demo.b"));
        tokio::pin!(call);
        assert!(futures::poll!(&mut call).is_pending());
        assert_eq!(stub.doc_keys_from_calls.lock().unwrap().len(), 1);

        clock.advance(tuning::Shown::default().tuning().hub_retry());
        let part = call.await.unwrap();
        assert_eq!(
            part,
            KeyPart {
                names: vec!["doc.demo.b".into()],
                next: Some("doc.demo.next".into()),
            }
        );
        assert_eq!(
            *stub.doc_keys_from_calls.lock().unwrap(),
            vec![
                ("doc.demo.".into(), Some("doc.demo.b".into())),
                ("doc.demo.".into(), Some("doc.demo.b".into())),
            ]
        );
    }
}
