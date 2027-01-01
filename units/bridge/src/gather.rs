//! The lines of cleared workers for the context layers, gathered into one turn
//! (hgl-ai#5111; design/v3/3-contracts.md, "bridge"). A `note.distil` waits for the next tick
//! of the schedule `distil` of the rules. The seat's document has the newest one
//! (`gathered`), so what is due rests on no bridge's memory. Without that schedule each note
//! has its turn at once.
use super::*;
use bindings::list;
use chrono::{DateTime, SecondsFormat};
use kit::{
    Place,
    command::MAX_REQUEST_BYTES,
    hub::{NOTES, nats::ACK_WAIT},
};

pub(super) const TICK: &str = "evt.scheduler.tick";
pub(super) const SCHEDULE: &str = "distil";
const NOTE: &str = "note.distil";

/// The most notes of one turn, as roles takes them (units/roles/src/lines.rs `MAX_NOTES`).
const MOST: usize = 50;

/// In a turn on several notes: what each is about, by its id.
pub(super) const ABOUTS: &str = "abouts";

/// In a turn whose silent death runs its notes again: who asked for its end.
pub(super) const ENDED_BY: &str = "ended_by";

/// How many places of the note stream are read at once, and how often in one pass.
const STRETCH: u64 = 32;
const STRETCHES: usize = 256;
/// How many stretches with no note are read before a pass gives up.
const EMPTY: usize = 32;

/// Whether the note is a worker's lines. One that names a task goes to its topic.
pub(super) fn is(msg: &Message) -> bool {
    msg.env.kind == NOTE && dispatch::task(msg).is_null()
}

/// Whether the document's `turn` is a control seat's own on such notes.
fn on_lines(turn: &Value) -> bool {
    let start = &turn["start"];
    start["notes"][0]["kind"] == NOTE.trim_start_matches("note.")
        && start["role"] != deputy::ROLE
        && turn.get("binding").is_none()
}

fn ids(value: &Value) -> Vec<String> {
    let ids = list(value, "notes").iter();
    ids.filter_map(|id| id.as_str().map(str::to_owned))
        .collect()
}

/// The hub's time of the newest tick that the seat's document `value` has.
fn tick_of(value: &Value) -> Option<Time> {
    let at = value["gathered"]["at"].as_str()?;
    Some(DateTime::parse_from_rfc3339(at).ok()?.to_utc())
}

/// The document with this tick. None: it has it, or a newer one.
fn gathered(value: &Value, tick: &Message) -> Option<Value> {
    let at = tick.accepted_at()?;
    if tick_of(value).is_some_and(|newest| newest >= at) {
        return None;
    }
    let mut next = value.clone();
    next["gathered"] = json!({"tick":tick.env.id,
        "at":at.to_rfc3339_opts(SecondsFormat::Nanos, true)});
    Some(next)
}

/// Which of a seat's notes of this kind may go, by the rules and by its document.
pub(super) struct Due {
    scheduled: bool,
    tick: Option<Time>,
    /// The notes of each turn that died and runs once more.
    again: Vec<Vec<String>>,
}

impl Due {
    pub fn of(role: &str, rules: &Value, value: &Value) -> Self {
        Self {
            scheduled: role != deputy::ROLE && rules["schedules"][SCHEDULE].is_object(),
            tick: tick_of(value),
            again: list(value, "again").iter().map(ids).collect(),
        }
    }

    /// The same for a turn that takes the notes from before the tick `covered` alone: of one
    /// that came since, some can still be on their way here.
    pub fn through(mut self, covered: Option<Time>) -> Self {
        if let (Some(tick), Some(covered)) = (&mut self.tick, covered) {
            *tick = covered.min(*tick);
        }
        self
    }

    /// Whether the rules have the schedule, so that one turn takes all that are due.
    pub fn scheduled(&self) -> bool {
        self.scheduled
    }

    fn again(&self, msg: &Message) -> Option<&Vec<String>> {
        self.again.iter().find(|notes| notes.contains(&msg.env.id))
    }

    /// Whether the note waits for a tick. That is its course, and no stall.
    pub fn waits(&self, msg: &Message) -> bool {
        let ticked = || {
            let taken = msg.accepted_at();
            self.tick
                .is_some_and(|tick| taken.is_none_or(|taken| tick > taken))
        };
        is(msg) && self.scheduled && self.again(msg).is_none() && !ticked()
    }

    /// Whether its turn takes those that are due beside it, so that the inbox is to have
    /// given them. A turn that runs again has its notes from the document.
    pub fn with_others(&self, msg: &Message) -> bool {
        is(msg) && self.scheduled && self.again(msg).is_none()
    }
}

/// The seat's reader of the ticks, and whether its inbox has given what it had.
#[derive(Default)]
pub(super) struct Gather {
    /// The ticks of the schedule alone. None until the first note that waits for one: the
    /// hub keeps the reader's place, and gives a new one every tick that it holds.
    ticks: Option<kit::Deliveries>,
    /// When the inbox last gave a note.
    last: Time,
    /// The first tick whose turn has not begun, and when that waits for no more notes.
    target: Option<Time>,
    until: Option<Time>,
    /// The place in the note stream up to which every note of the seat was seen.
    seen: u64,
    /// The next place to read behind a hole in the stream that begins there.
    beyond: u64,
    /// A note from after that tick was read, and every one before it ([`SeatRt::survey`]).
    met: bool,
    /// Not before this is the stream read again.
    look: Time,
    whole: bool,
    /// A person's end of the turn that runs, while it is not known whether it is kept.
    ending: Option<Ending>,
}

struct Ending {
    turn: String,
    by: String,
    decided: service::Decided,
}

impl Gather {
    /// The inbox is read from now on. After a start it gives the notes that wait one by one,
    /// and a turn that began with the first would leave the others to the next.
    /// `through`: the place up to which it has given notes before.
    pub fn open(now: Time, through: u64) -> Self {
        Self {
            ticks: None,
            last: now,
            target: None,
            until: None,
            seen: through,
            beyond: 0,
            met: false,
            look: now,
            whole: false,
            ending: None,
        }
    }

    /// The same for an inbox that was not read for a time.
    pub fn resumed(&mut self, now: Time) {
        let (ticks, ending) = (self.ticks.take(), self.ending.take());
        *self = Self {
            ticks,
            ending,
            ..Self::open(now, self.seen)
        };
    }

    /// The notes from before `tick` are to go. One of them can still be on its way here, so
    /// they wait for it from now on, and no longer than an acknowledgement wait.
    fn begin(&mut self, tick: Time, now: Time) {
        self.target = Some(tick);
        self.until = Some(now + ACK_WAIT);
        self.met = false;
        // What came since the last read can be in the hole that it saw.
        self.beyond = 0;
        self.look = now;
        self.whole = false;
    }

    /// The tick whose notes the next turn takes.
    pub fn covers(&self) -> Option<Time> {
        self.target
    }

    /// A new tick. While notes of one before it wait for their turn (`waiting`), it changes
    /// nothing for them: ticks that come one soon after another put off no turn.
    fn ticked(&mut self, tick: Time, waiting: bool, now: Time) {
        if !waiting {
            self.last = now;
            self.begin(tick, now);
        }
    }

    /// The inbox gave the note at `seq`. It gives new ones in the stream's order.
    pub fn came(&mut self, now: Time, seq: u64) {
        self.last = now;
        self.seen = self.seen.max(seq);
    }

    /// Whether the seat has every note from before the tick: once the stream was read past it
    /// and the inbox was quiet for a beat. At the latest an acknowledgement wait after the
    /// tick: a note that comes later goes into the next turn.
    pub fn whole(&mut self, now: Time) -> bool {
        let quiet = now >= self.last + tuning::beat();
        self.whole |= (quiet && self.met) || self.until.is_some_and(|until| now >= until);
        self.whole
    }

    /// Read no tick any more. One that is not acknowledged comes again.
    pub fn close(&mut self) {
        self.ticks = None;
    }

    /// The next tick of the schedule. Never one where no reader is open.
    pub async fn next(&mut self) -> Result<Option<Delivery>> {
        let Some(ticks) = &mut self.ticks else {
            return std::future::pending().await;
        };
        Ok(Some(ticks.next().await.context("the ticks ended")??))
    }

    /// Each seat has a reader of its own: with one for the host, a tick that came while
    /// another host had the seat would be gone.
    async fn follow(&mut self, bus: &Bus, name: &str) -> Result<()> {
        if self.ticks.is_some() {
            return Ok(());
        }
        let durable = format!("{SCHEDULE}-{name}");
        let all = bus.hub.consume(&durable, &[TICK.to_owned()]).await?;
        let of = bus.clone();
        let ticks = all.filter_map(move |given| {
            let bus = of.clone();
            async move { sifted(&bus, given).await }
        });
        self.ticks = Some(ticks.boxed());
        Ok(())
    }
}

/// Keep a tick of the schedule. The others are settled here, so that they are no step of the
/// seat loop.
async fn sifted(
    bus: &Bus,
    given: kit::hub::Result<Delivery>,
) -> Option<kit::hub::Result<Delivery>> {
    let d = match given {
        Ok(d) => d,
        Err(error) => return Some(Err(error)),
    };
    let by_contract = d.message.as_ref().is_ok_and(|tick| {
        tick.env.kind == TICK
            && tick.env.v == 1
            && tick.env.sender == "scheduler"
            && tick.accepted_at().is_some()
            && bus.check("evt.scheduler.tick.v1", &tick.body).is_ok()
    });
    let ours = |tick: &Message| tick.body["schedule"] == SCHEDULE;
    if by_contract && d.message.as_ref().is_ok_and(ours) {
        return Some(Ok(d));
    }
    let settled = if by_contract {
        d.ack().await
    } else {
        d.term().await
    };
    if let Err(error) = settled {
        tracing::warn!("the tick at {} comes again: {error}", d.place());
    }
    None
}

impl SeatRt {
    /// Read the ticks once a note waits for one.
    pub(super) async fn follow_ticks(&mut self, bus: &Bus, state: &RunState) -> Result<()> {
        let due = Due::of(&self.cfg.role, &state.rules, &Value::Null);
        let mut notes = self.pending.iter().filter_map(|d| d.message.as_ref().ok());
        if due.scheduled && notes.any(is) {
            self.gather.follow(bus, &self.cfg.name).await?;
        }
        Ok(())
    }

    /// The tick is in the seat's document before it is acknowledged.
    pub(super) async fn ticked(&mut self, bus: &Bus, d: Delivery) -> Result<()> {
        let tick = d.message.as_ref().ok().context("no tick")?;
        let mut doc = bus.record(&self.doc).await?;
        if let Some(next) = gathered(&doc.value, tick) {
            doc.save(bus, next).await?;
            let target = self.gather.target;
            let waiting = target.is_some_and(|target| self.has_lines(target, false));
            let at = tick.accepted_at().context("a tick with no time")?;
            self.gather.ticked(at, waiting, bus.hub.clock().now());
        }
        drop(doc);
        Ok(d.ack().await?)
    }

    /// The notes of this kind that a cause keeps back which is over: their turn has room now.
    fn with_room(&self, state: &RunState, value: &Value, now: Time) -> Result<Vec<String>> {
        let mut found = Vec::new();
        for d in &self.pending {
            let Some(msg) = d.message.as_ref().ok().filter(|msg| is(msg)) else {
                continue;
            };
            if self.known.stays(msg) || !self.known.stuck(msg) {
                continue;
            }
            let id = &msg.env.id;
            let row = deputy::owed(value, id);
            let beside = row.map(|row| beside(&self.pending, row, id)).transpose()?;
            let job = job(&self.cfg, value, state, (msg, d.delivered), beside, now)?;
            if too_large(&job, row.is_some())?.is_none() {
                found.push(id.clone());
            }
        }
        Ok(found)
    }

    /// End a turn whose silent death runs its notes again by a person's decision, which is kept
    /// first. The turn cannot refuse it any more: what is accepted holds after a restart, and
    /// what is refused is not kept. While neither is known the turn hears nothing, and a beat
    /// asks again.
    pub(super) async fn keep_end(
        &mut self,
        bus: &Bus,
        decided: service::Decided,
        by: &str,
    ) -> Result<Reply> {
        if let Some(unread) = &self.held {
            return Ok(Reply::refused(format!(
                "the end cannot be kept, and a restart would run the turn again: {unread}. \
                 Repair that, and ask again"
            )));
        }
        let run = self.running.as_mut().context("no running turn")?;
        self.gather.ending = None;
        match ended(bus, &self.doc, &run.id, by).await {
            Kept::Yes => Ok(run.send(decided)),
            Kept::No(error) => Err(error),
            Kept::Unknown(error) => {
                tracing::warn!("whether the end of {} is kept: {error:#}", run.id);
                self.gather.ending = Some(Ending {
                    turn: run.id.clone(),
                    by: by.into(),
                    decided,
                });
                Ok(Reply::refused(
                    "it is not known yet whether the end is kept, so the turn goes on. It is \
                     tried again by itself, and the turn ends once it is kept: ask again to \
                     hear of that",
                ))
            }
        }
    }

    /// Carry through an end of which it was not known whether it is kept.
    pub(super) async fn settle_end(&mut self, bus: &Bus) {
        if self.held.is_some() {
            return;
        }
        let Some(ending) = self.gather.ending.take() else {
            return;
        };
        let runs = self.running.as_mut();
        let Some(run) = runs.filter(|run| run.id == ending.turn && !run.ending) else {
            return;
        };
        match ended(bus, &self.doc, &ending.turn, &ending.by).await {
            Kept::Yes => {
                run.send(ending.decided);
            }
            Kept::No(error) => {
                tracing::warn!("the end of {} is not kept: {error:#}", ending.turn);
            }
            Kept::Unknown(error) => {
                tracing::warn!("whether the end of {} is kept: {error:#}", ending.turn);
                self.gather.ending = Some(ending);
            }
        }
    }

    /// Whether lines from before the tick wait here, also those that something else keeps
    /// back where `stuck`.
    fn has_lines(&self, tick: Time, stuck: bool) -> bool {
        let mut notes = self.pending.iter().filter_map(|d| d.message.as_ref().ok());
        notes.any(|msg| {
            is(msg)
                && msg.accepted_at().is_none_or(|taken| tick > taken)
                && (stuck || !self.known.stuck(msg))
        })
    }

    /// Take in what the hub has for the seat from before the tick and the inbox has not given
    /// yet, however long that takes. The stream is read by place from the last note that the
    /// inbox gave, over those of other seats. Only a note from after the tick, whatever seat it
    /// is for, shows that all from before it were read: places with none can be a hole as well
    /// as the end. They are read again at the next beat.
    pub(super) async fn survey(&mut self, bus: &Bus, state: &RunState) -> Result<()> {
        let now = bus.hub.clock().now();
        let (scheduled, newest) = {
            let doc = self.doc.lock().await;
            // The rules or the topics can have changed since a note had no room.
            for id in self.with_room(state, &doc.value, now)? {
                self.known.forget_why(&id);
            }
            let due = Due::of(&self.cfg.role, &state.rules, &doc.value);
            (due.scheduled, tick_of(&doc.value))
        };
        let Some(newest) = newest.filter(|_| scheduled) else {
            return Ok(());
        };
        let target = self.gather.target;
        let tick = match target.filter(|target| self.has_lines(*target, false)) {
            Some(target) => target,
            // The notes of that one are gone, or it was met by a bridge before this one.
            None if self.has_lines(newest, target.is_none()) => {
                self.gather.begin(newest, now);
                newest
            }
            None => return Ok(()),
        };
        if self.gather.met || now < self.gather.look {
            return Ok(());
        }
        let read = match unread(bus, self.gather.seen, self.gather.beyond, tick).await {
            Ok(read) => read,
            // The next pass reads on, and the wait has its end without it.
            Err(error) => {
                tracing::warn!("the notes from before the tick are not all known: {error:#}");
                self.gather.look = now + tuning::beat();
                return Ok(());
            }
        };
        for msg in read.notes {
            let ours = msg.env.to.as_deref() == Some(self.cfg.name.as_str());
            if ours && !self.pending.iter().any(|d| *d.place() == msg.place) {
                // Its own delivery takes the place of this one when it comes.
                self.take_in(bus, Delivery::detached(msg), None).await?;
            }
        }
        self.gather.seen = self.gather.seen.max(read.through);
        self.gather.met = read.met;
        self.gather.beyond = read.next;
        if read.empty {
            self.gather.look = now + tuning::beat();
        }
        Ok(())
    }

    /// Have here every note that runs once more, by the rows of the seat's document. The
    /// inbox may give one late, or not at all where a `moved` note brought it, which is
    /// settled once the first turn is its end.
    pub(super) async fn reassemble(&mut self, bus: &Bus) -> Result<()> {
        let mut doc = bus.record(&self.doc).await?;
        let of_lines = |row: &&Value| row["notes"].is_array();
        let mut gone = Vec::new();
        let rows = list(&doc.value, "again").iter().filter(of_lines);
        let wanted: Vec<String> = rows.flat_map(ids).collect();
        for id in wanted {
            let here = |d: &Delivery| d.message.as_ref().is_ok_and(|msg| msg.env.id == id);
            if self.pending.iter().any(here) {
                continue;
            }
            match bus.hub.fetch(&id).await?.filter(is) {
                // Its own delivery takes the place of this one where it still comes.
                Some(msg) => held::queue(&mut self.pending, Delivery::detached(msg)),
                None => gone.push(id),
            }
        }
        if gone.is_empty() {
            return Ok(());
        }
        tracing::warn!("the hub holds these notes no longer, so they do not run again: {gone:?}");
        let mut next = doc.value.clone();
        let mut rows = list(&next, "again").to_vec();
        for row in rows.iter_mut().filter(|row| row["notes"].is_array()) {
            let mut notes = ids(row);
            notes.retain(|id| !gone.contains(id));
            row["notes"] = json!(notes);
        }
        rows.retain(|row| row["notes"] != json!([]));
        if !rows.is_empty() {
            next["again"] = json!(rows);
        } else if let Some(fields) = next.as_object_mut() {
            fields.remove("again");
        }
        doc.save(bus, next).await
    }

    /// How many notes something keeps back. One that waits for its tick is none of them.
    pub(super) fn kept_back(&self, state: &RunState, value: &Value) -> usize {
        let due = Due::of(&self.cfg.role, &state.rules, value);
        let waits = |d: &&Delivery| d.message.as_ref().is_ok_and(|msg| due.waits(msg));
        self.pending.len() - self.pending.iter().filter(waits).count()
    }
}

/// What [`unread`] found.
struct Read {
    /// The workers' lines, whatever seat they are for.
    notes: Vec<Message>,
    /// The last place that has a note from before the tick.
    through: u64,
    /// Where the next read goes on.
    next: u64,
    /// The next note is from after the tick.
    met: bool,
    /// No note was found for a long way: a hole, or the end of the stream for now.
    empty: bool,
}

/// The notes on the hub from after the place `from` that it took before `tick`. The one at
/// `from` is known, but can be from after the tick itself: then the inbox, which gives new
/// notes in their order, has given every one from before it. Where no other follows it at
/// once, the read goes on at `beyond`, where the one before this ended in a hole.
async fn unread(bus: &Bus, from: u64, beyond: u64, tick: Time) -> Result<Read> {
    let mut read = Read {
        notes: Vec::new(),
        through: from,
        next: from.max(1),
        met: false,
        empty: false,
    };
    let mut empty = 0;
    for part in 0..STRETCHES {
        let places = (read.next..read.next + STRETCH).map(|seq| {
            let hub = bus.hub.clone();
            async move { hub.read_at(&Place::new(NOTES, seq)).await }
        });
        read.next += STRETCH;
        empty += 1;
        for msg in futures::future::join_all(places).await {
            let Some(msg) = msg? else {
                continue;
            };
            if msg.accepted_at().is_some_and(|taken| taken > tick) {
                read.met = true;
                return Ok(read);
            }
            if msg.place.seq == from {
                continue;
            }
            empty = 0;
            read.through = msg.place.seq;
            if is(&msg) {
                read.notes.push(msg);
            }
        }
        if part == 0 && empty > 0 {
            read.next = read.next.max(beyond);
        }
        if empty == EMPTY {
            read.empty = true;
            break;
        }
    }
    Ok(read)
}

/// The write of a note's end: its document with the turn, and the revision that it replaces.
pub(super) struct Claim {
    pub key: String,
    pub note: Value,
    pub at: Option<Revision>,
}

impl Claim {
    /// False: another write was first.
    pub async fn write(mut self, bus: &Bus, turn: &Value) -> Result<bool> {
        ends(&mut self.note, turn);
        match bus.put(&self.key, self.note, self.at).await {
            Err(kit::HubError::Conflict { .. }) => Ok(false),
            // An unknown outcome must be resolved by recovery, never by guessing that the
            // write failed.
            other => {
                other?;
                Ok(true)
            }
        }
    }
}

fn ends(note: &mut Value, turn: &Value) {
    note["end"] = json!({"kind":"turn","turn":turn["id"],"at":turn["started_at"]});
    ways::settle(note, "done");
}

/// Whether roles takes the note beside others (units/roles/src/lines.rs, `check`): it refuses
/// the whole request for one that it does not. Such a note, as one that was moved here from
/// another seat, has a turn of its own, so that it costs no other one its turns.
pub(super) fn fits(bus: &Bus, cfg: &SeatConfig, msg: &Message) -> bool {
    let env = &msg.env;
    let host = env.sender.strip_prefix("bridge.");
    is(msg)
        && env.v == 1
        && env.to.as_deref() == Some(cfg.name.as_str())
        && env.to_parts.is_none()
        && env.about.as_ref().is_none_or(|about| about.issue.is_none())
        && host.is_some_and(kit::hub::is_host)
        && bus.check("note.distil.v1", &msg.body).is_ok()
        // The contract cannot say this one.
        && !list(&msg.body, "lines").is_empty()
}

fn bytes(value: &Value) -> Result<usize> {
    Ok(serde_json::to_vec(value)?.len())
}

/// The bytes of the notes of `row` that go beside `first` into the turn that runs again.
pub(super) fn beside(pending: &VecDeque<Delivery>, row: &Value, first: &str) -> Result<usize> {
    let mut notes = ids(row);
    notes.retain(|id| id != first);
    let mut sum = 0;
    for d in pending {
        if let Ok(msg) = &d.message
            && notes.contains(&msg.env.id)
        {
            // With the comma before it.
            sum += bytes(&completion::note_row(msg, d.delivered))? + 1;
        }
    }
    Ok(sum)
}

/// The turn on a worker's lines by the seat's document `value`. One that runs again had room
/// the first time for all its notes, and `beside` has the bytes of the others. Where the
/// topics have grown since, it goes without their list, which says only what else the seat
/// has, so that the notes stay together.
pub(super) fn job(
    cfg: &SeatConfig,
    value: &Value,
    state: &RunState,
    (msg, delivered): (&Message, u64),
    beside: Option<usize>,
    now: Time,
) -> Result<Job> {
    let mut job = Job::by_rules(cfg, &value["topics"], state, msg, delivered, now);
    if let Some(beside) = beside
        && bytes(&job.request)? + beside > MAX_REQUEST_BYTES
        && let Some(request) = job.request.as_object_mut()
    {
        request.remove("topics");
    }
    Ok(job)
}

/// Why no turn can take the first note of `job`, and what helps: roles reads no request over
/// the limit. A note that is `owed` a second turn has its end, so no override drops it.
pub(super) fn too_large(job: &Job, owed: bool) -> Result<Option<String>> {
    let bytes = bytes(&job.request)?;
    let way = match owed {
        false => "so only a drop gets past it",
        true => {
            "so its second turn waits, and starts by itself once there is room: take back or \
             shorten one of the owner's ways of working (`ways` in `hgl-ai rules`)"
        }
    };
    Ok((bytes > MAX_REQUEST_BYTES).then(|| {
        format!(
            "the request of its turn would have {bytes} bytes, over the {MAX_REQUEST_BYTES} \
             that a role reads, {way}"
        )
    }))
}

/// Take out of `pending`, the oldest first, the notes that go into the turn of `job` beside
/// its first one: those that are due, or for a turn that runs again (`row`) those of the
/// first try. As many as the turn and its request may have.
pub(super) async fn others(
    bus: &Bus,
    cfg: &SeatConfig,
    known: &passed::Known,
    pending: &mut VecDeque<Delivery>,
    job: &mut Job,
    due: &Due,
    row: Option<&Value>,
) -> Result<Vec<(Delivery, Claim)>> {
    let same = row.map(ids);
    let mut room = MAX_REQUEST_BYTES.saturating_sub(bytes(&job.request)?);
    // What a note may have that is the only one of its request.
    let alone = room + bytes(&job.request["notes"][0])?;
    let mut found = Vec::new();
    let mut i = 0;
    while found.len() + 1 < MOST
        && let Some(d) = pending.get(i)
    {
        let goes = d.message.as_ref().ok().filter(|msg| {
            let id = &msg.env.id;
            let takes = match &same {
                Some(same) => same.contains(id),
                None => !due.waits(msg) && due.again(msg).is_none() && fits(bus, cfg, msg),
            };
            takes && !known.stays(msg) && !list(&job.turn, "notes").iter().any(|n| n == id)
        });
        let Some(msg) = goes else {
            i += 1;
            continue;
        };
        let key = dispatch::note_key(&msg.env.id);
        let old = bus.hub.doc_get(&key).await?;
        let free = |note: &Value| {
            passed::readable(bus, &msg.env.id, note)
                && note.get(passed::GIVEN_UP).is_none()
                && ways::ours(&cfg.name, &note["seat"])
                && (same.is_some() || note.get("end").is_none())
        };
        let note = match &old {
            Some(old) if free(&old.value) => {
                completion::taken(bus, &cfg.name, msg).await?;
                old.value.clone()
            }
            // The pass that comes to it as the first note settles it.
            Some(_) => {
                i += 1;
                continue;
            }
            None => json!({"seat":cfg.seat(),"note":msg.env.id,"seq":msg.place.seq}),
        };
        let row = completion::note_row(msg, d.delivered);
        let bytes = bytes(&row)?;
        if bytes > alone {
            // It has no turn at all ([`too_large`]), so none of the later ones waits for it.
            i += 1;
            continue;
        }
        // With the comma before it.
        if bytes + 1 > room {
            break;
        }
        room -= bytes + 1;
        job.add(cfg, msg, row);
        let at = old.map(|old| old.revision);
        let d = pending.remove(i).context("no note")?;
        found.push((d, Claim { key, note, at }));
    }
    Ok(found)
}

/// The row of those notes of `row` that the second turn had no room for, and that wait here.
pub(super) fn left(pending: &VecDeque<Delivery>, row: &Value) -> Option<Value> {
    let waits = pending.iter().filter_map(|d| d.message.as_ref().ok());
    let waits: Vec<_> = waits.map(|msg| msg.env.id.as_str()).collect();
    let mut notes = ids(row);
    notes.retain(|id| waits.contains(&id.as_str()));
    (!notes.is_empty()).then(|| json!({"notes":notes,"turn":row["turn"]}))
}

/// Put back the notes of a turn that did not start.
pub(super) fn requeue(
    pending: &mut VecDeque<Delivery>,
    first: Delivery,
    more: Vec<(Delivery, Claim)>,
) {
    held::queue(pending, first);
    for (d, _) in more {
        held::queue(pending, d);
    }
}

/// Keep what the note `id` is about, which was just added to the turn. The first one has the
/// turn's own `about` until then.
pub(super) fn add_about(turn: &mut Value, id: &str, about: Value) {
    if turn.get(ABOUTS).is_none()
        && let Some(first) = ids(turn).first()
    {
        turn[ABOUTS] = json!({first: turn["about"]});
    }
    turn[ABOUTS][id] = about;
    share_about(turn);
}

/// The turn's events are about what all its notes are about, or about nothing.
fn share_about(turn: &mut Value) {
    let Some(abouts) = turn.get(ABOUTS) else {
        return;
    };
    let notes = ids(turn);
    let mut of = notes.iter().map(|id| &abouts[id.as_str()]);
    let shared = of.next().filter(|first| of.all(|about| about == *first));
    match shared.filter(|about| about.is_object()).cloned() {
        Some(about) => turn["about"] = about,
        None => {
            if let Some(fields) = turn.as_object_mut() {
                fields.remove("about");
            }
        }
    }
}

/// Take the notes `gone` out of a turn, which has others.
pub(super) fn trim(turn: &mut Value, gone: &[String]) {
    let stays = |id: &Value| !gone.iter().any(|gone| id == gone.as_str());
    if let Some(notes) = turn["notes"].as_array_mut() {
        notes.retain(stays);
    }
    if let Some(notes) = turn["start"]["notes"].as_array_mut() {
        notes.retain(|note| stays(&note["id"]));
    }
    let mut notices = vec![turn["notice"].take()];
    notices.extend(list(turn, "more").iter().cloned());
    notices.retain(|notice| stays(&notice["note"]));
    if let Some(fields) = turn.as_object_mut() {
        fields.remove("more");
        fields.remove("notice");
    }
    let mut notices = notices.into_iter();
    if let Some(first) = notices.next() {
        turn["notice"] = first;
    }
    let more: Vec<_> = notices.collect();
    if !more.is_empty() {
        turn["more"] = json!(more);
    }
    share_about(turn);
}

/// Whether the end in a note's document is by `turn`, or by the one that it runs again.
fn has(turn: &Value, note: &Value) -> bool {
    let end = &note["end"];
    end["kind"] == "turn"
        && (end["turn"] == turn["id"]
            || (turn["again"].is_object() && end["turn"] == turn["again"]["turn"]))
}

async fn has_any(bus: &Bus, turn: &Value) -> Result<bool> {
    for id in ids(turn) {
        let note = bus.hub.doc_get(&dispatch::note_key(&id)).await?;
        if note.is_some_and(|note| has(turn, &note.value)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The document of a note of the turn that has none yet.
fn fresh(value: &Value, id: &str) -> Value {
    let mut note = json!({"seat":value["seat"],"note":id});
    let mut rows = list(&value["turn"]["start"], "notes").iter();
    if let Some(seq) = rows.find(|row| row["id"] == id).and_then(|r| r.get("seq")) {
        note["seq"] = seq.clone();
    }
    note
}

/// The turn of a seat's document that a bridge before this one started, with the notes that
/// are its own. A stop between two of the notes' ends leaves some without one: they get it
/// here, so that none is left out and none has two turns. A note that was dropped or moved
/// first is taken out. None: no note has its end by the turn, so it never ran.
pub(super) async fn claimed(bus: &Bus, value: &Value) -> Result<Option<Value>> {
    let turn = &value["turn"];
    let notes = ids(turn);
    if notes.len() == 1 {
        let note = completion::admission(bus, value).await?;
        return Ok(note.map(|_| turn.clone()));
    }
    if !has_any(bus, turn).await? {
        return Ok(None);
    }
    let mut gone = Vec::new();
    for id in notes {
        if !claim(bus, value, &id).await? {
            gone.push(id);
        }
    }
    let mut turn = turn.clone();
    if !gone.is_empty() {
        trim(&mut turn, &gone);
    }
    Ok(Some(turn))
}

/// Give a note of the document's turn its end. False: it is not the turn's.
async fn claim(bus: &Bus, value: &Value, id: &str) -> Result<bool> {
    let (turn, key) = (&value["turn"], dispatch::note_key(id));
    let name = value["seat"]["name"].as_str().context("no seat")?;
    loop {
        let old = bus.hub.doc_get(&key).await?;
        let note = match &old {
            Some(old) if !passed::readable(bus, id, &old.value) => return Ok(false),
            Some(old) if old.value.get("end").is_some() => return Ok(has(turn, &old.value)),
            Some(old) if !ways::ours(name, &old.value["seat"]) => return Ok(false),
            Some(old) => old.value.clone(),
            None => fresh(value, id),
        };
        let at = old.map(|old| old.revision);
        let key = key.clone();
        if (Claim { key, note, at }).write(bus, turn).await? {
            return Ok(true);
        }
    }
}

/// Fence the notes of a turn that never ran: the bridge that began it cannot write their
/// ends any more. True: it wrote one first, and the turn is to be looked at again.
pub(super) async fn fence(bus: &Bus, value: &Value) -> Result<bool> {
    let turn = &value["turn"];
    for id in ids(turn) {
        let key = dispatch::note_key(&id);
        loop {
            let old = bus.hub.doc_get(&key).await?;
            let note = match &old {
                Some(old)
                    if old.value.get("end").is_some()
                        || !passed::readable(bus, &id, &old.value) =>
                {
                    break;
                }
                Some(old) => old.value.clone(),
                None => fresh(value, &id),
            };
            match bus.put(&key, note, old.map(|old| old.revision)).await {
                Err(kit::HubError::Conflict { .. }) => continue,
                other => other?,
            };
            break;
        }
    }
    has_any(bus, turn).await
}

/// The row of the notes that run once more, where `turn` died by its result `out` before it
/// asked the forge for anything. One that a person ended did not die, whatever its command
/// made of that, and after a second death the notes are over: the end of the turn names them.
pub(super) fn died(turn: &Value, out: &TurnOut) -> Option<Value> {
    let ending = out.ending.as_ref().map(|ending| &ending["kind"]);
    let ended =
        turn.get(ENDED_BY).is_some() || ending.is_some_and(|kind| kind == "controller-ended");
    if !on_lines(turn) || out.outcome == "clean" || ended {
        return None;
    }
    if turn.get("again").is_some() || !list(turn, "spoke").is_empty() {
        let (id, notes) = (&turn["id"], ids(turn).join(", "));
        tracing::warn!("turn {id} died, and its notes do not run again: {notes}");
        return None;
    }
    Some(json!({"notes":turn["notes"],"turn":turn["id"]}))
}

/// Whether the turn runs again on notes that keep the end by the first one. That was stated
/// with the first turn, and they get no other.
pub(super) fn ended_before(turn: &Value) -> bool {
    turn["again"].is_object()
}

/// Whether a person's end is in the seat's document.
pub(super) enum Kept {
    Yes,
    No(anyhow::Error),
    /// The hub said neither.
    Unknown(anyhow::Error),
}

/// Keep in a turn whose silent death runs its notes again that `by` ended it, before that is
/// answered: a restart that cuts it short then does not take it for one that died.
pub(super) async fn ended(bus: &Bus, doc: &Document, turn: &str, by: &str) -> Kept {
    let mut doc = match bus.record(doc).await {
        Ok(doc) => doc,
        Err(error) => {
            // An earlier try can still be open, and the hub have made its write.
            let doc = doc.lock().await;
            let open = doc.writing.as_ref().map(|write| &write.value["turn"]);
            return match open.is_some_and(|turn| turn.get(ENDED_BY).is_some()) {
                true => Kept::Unknown(error),
                false => Kept::No(error),
            };
        }
    };
    let runs = &doc.value["turn"];
    let keeps =
        on_lines(runs) || (runs["start"]["role"] == deputy::ROLE && runs.get("binding").is_none());
    if runs["id"] != turn || !keeps || runs.get(ENDED_BY).is_some() {
        return Kept::Yes;
    }
    let mut next = doc.value.clone();
    next["turn"][ENDED_BY] = json!(by);
    let Err(error) = doc.save(bus, next).await else {
        return Kept::Yes;
    };
    if doc.writing.is_none() {
        return Kept::No(error);
    }
    // The hub can have made the write and lost its answer. This finds it, or rules it out.
    match doc.reconcile(bus).await {
        Ok(()) if doc.value["turn"].get(ENDED_BY).is_some() => Kept::Yes,
        Ok(()) => Kept::No(error),
        Err(error) => Kept::Unknown(error),
    }
}

/// Note in the turn on workers' lines that the request `id` to the forge goes out. It is
/// written before that, so a turn is known to have opened a task wherever it may have.
pub(super) async fn writes(bus: &Bus, doc: &Document, turn: &str, id: &str) -> Result<()> {
    let mut doc = bus.record(doc).await?;
    if !on_lines(&doc.value["turn"]) {
        return Ok(());
    }
    ensure!(doc.value["turn"]["id"] == turn, "turn ended");
    let mut next = doc.value.clone();
    deputy::says(&mut next["turn"], id);
    doc.save(bus, next).await
}

/// No unit took that request, so nothing came of it.
pub(super) async fn unwritten(bus: &Bus, doc: &Document, turn: &str, id: &str) -> Result<()> {
    let mut doc = bus.record(doc).await?;
    let mut next = doc.value.clone();
    deputy::unsaid(&mut next, turn, id);
    if next != doc.value {
        doc.save(bus, next).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::{Clock, testing::player::Player};

    fn at(text: &str) -> Time {
        DateTime::parse_from_rfc3339(text).unwrap().to_utc()
    }

    fn message(kind: &str, id: &str, seq: u64, taken: &str, body: Value) -> Message {
        let (env, body) = Draft::new(kind, body)
            .id(id)
            .stamp("bridge.one", &kit::ScriptedClock::at_epoch());
        let place = kit::Place::new("notes", seq).with_accepted_at(at(taken));
        Message { env, body, place }
    }

    fn lines(id: &str, taken: &str) -> Message {
        message(NOTE, id, 1, taken, json!({}))
    }

    fn scheduled() -> Value {
        json!({"schedules":{"distil":{}}})
    }

    #[test]
    fn a_note_is_due_by_the_whole_instant_of_the_newest_tick() {
        let tick = |id: &str, taken: &str| message(TICK, id, 1, taken, json!({}));
        let first = tick("first", "2026-12-25T02:00:00.900000001Z");
        let value = gathered(&json!({}), &first).unwrap();
        assert_eq!(
            value["gathered"],
            json!({"tick":"first","at":"2026-12-25T02:00:00.900000001Z"})
        );
        // It again, and an older one that comes late.
        assert!(gathered(&value, &first).is_none());
        let older = tick("older", "2026-12-25T02:00:00.9Z");
        assert!(gathered(&value, &older).is_none());

        let due = Due::of("architect", &scheduled(), &value);
        for (taken, waits) in [
            ("2026-12-25T01:59:59Z", false),
            ("2026-12-25T02:00:00.1Z", false),
            ("2026-12-25T02:00:00.900000001Z", true),
            ("2026-12-25T02:00:00.95Z", true),
        ] {
            assert_eq!(due.waits(&lines("one", taken)), waits, "{taken}");
        }
        // The same instants, written otherwise.
        let short = json!({"gathered":{"tick":"t","at":"2026-12-25T02:00:01Z"}});
        let due = Due::of("architect", &scheduled(), &short);
        assert!(!due.waits(&lines("one", "2026-12-25T02:00:00.95Z")));
        assert!(due.waits(&lines("one", "2026-12-25T02:00:01.000Z")));
    }

    #[test]
    fn only_a_worker_lines_note_under_the_schedule_waits() {
        let note = lines("one", "2026-12-25T02:00:00Z");
        let none = json!({});
        assert!(Due::of("architect", &scheduled(), &none).waits(&note));
        assert!(!Due::of("architect", &none, &none).waits(&note));
        assert!(!Due::of(deputy::ROLE, &scheduled(), &none).waits(&note));
        let other = message("note.assign", "a", 1, "2026-12-25T02:00:00Z", json!({}));
        assert!(!Due::of("architect", &scheduled(), &none).waits(&other));
        // One that runs again has had its tick, or a `deliver`.
        let again = json!({"again":[{"notes":["one"],"turn":"t"}]});
        let due = Due::of("architect", &scheduled(), &again);
        assert!(!due.waits(&note) && !due.with_others(&note));
    }

    #[test]
    fn an_inbox_is_whole_once_it_was_quiet_for_a_beat_and_at_the_latest_after_its_wait() {
        let start = at("2026-12-25T02:00:00Z");
        let after = |secs: i64| start + chrono::Duration::seconds(secs);
        let mut gather = Gather::open(start, 0);
        gather.came(after(20), 4);
        assert!(!gather.whole(after(50)), "the stream was not read");
        gather.met = true;
        assert!(!gather.whole(after(49)));
        assert!(gather.whole(after(50)));
        // It stays so with the notes that come then.
        gather.came(after(51), 3);
        assert!(gather.whole(after(52)));
        gather.resumed(after(60));
        assert_eq!(gather.seen, 4);
        assert!(!gather.whole(after(61)));
        // With no tick nothing is waited for, and no time runs out.
        assert!(!gather.whole(after(60) + ACK_WAIT));
        // The first one comes late, and has the whole wait before it.
        let late = after(359);
        gather.ticked(late, false, late);
        assert!(!gather.whole(after(361)));
        assert!(!gather.whole(late + chrono::Duration::seconds(299)));
        assert!(gather.whole(late + ACK_WAIT));
    }

    /// The rules take a schedule of every ten seconds.
    #[test]
    fn ticks_that_come_soon_after_another_put_off_no_turn() {
        let start = at("2026-12-25T02:00:00Z");
        let after = |secs: i64| start + chrono::Duration::seconds(secs);
        for (busy, expected) in [(false, 30), (true, 300)] {
            let mut gather = Gather::open(after(-60), 0);
            let first = (0..100).map(|n| n * 10).find(|secs| {
                let now = after(*secs);
                gather.ticked(now, *secs > 0, now);
                assert_eq!(gather.target, Some(start));
                if busy {
                    gather.came(now, 1);
                }
                // The stream shows a note from after the first tick.
                gather.met |= *secs > 0;
                gather.whole(now)
            });
            assert_eq!(first, Some(expected), "{busy}");
        }
    }

    /// The inbox has not given the second note, and does not here at all. The stream has it.
    #[tokio::test(start_paused = true)]
    async fn a_note_from_before_the_tick_is_here_though_the_inbox_is_late() {
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let hub = p.hub.connect("bridge.second");
        let send = async |to: &str, id: &str| {
            let body = json!({"layer":"core","lines":[{"line":"Once.","rests_on":"WRK-1"}]});
            let note = Draft::new(NOTE, body).id(id);
            hub.send_note(to, note).await.unwrap().place
        };
        let one = send("architect", "one").await;
        // Notes that are not the seat's, and a hole of more than a stretch.
        for n in 0..STRETCH * 3 {
            let other = send("elsewhere", &format!("other-{n}")).await;
            if n > 8 {
                p.hub.remove(&other);
            }
        }
        let two = send("architect", "two").await;
        p.clock.advance(chrono::Duration::seconds(1));
        let tick = p.clock.now();
        let cfg = SeatConfig {
            name: "architect".into(),
            role: "architect".into(),
            binding: json!({"host":"first"}),
            text: String::new(),
        };
        let at = tick.to_rfc3339_opts(SecondsFormat::Nanos, true);
        let value = json!({"seat":cfg.seat(),"gathered":{"tick":"t","at":at}});
        let dir = tempfile::tempdir().unwrap();
        let first = bus.hub.fetch("one").await.unwrap().unwrap();
        let mut seat = SeatRt {
            unread: Default::default(),
            ends: Default::default(),
            held: None,
            keeper: None,
            renewed: false,
            done: None,
            known: Default::default(),
            desk: Default::default(),
            _lock: lock::SeatLocks::default()
                .serve(dir.path(), "architect")
                .unwrap()
                .unwrap(),
            activity: Activity::default(),
            said: None,
            doc: Arc::new(tokio::sync::Mutex::new(Record {
                name: seat::document("architect"),
                revision: None,
                value,
                lease: None,
                writing: None,
            })),
            topics: BTreeMap::new(),
            inbox: Box::pin(futures::stream::pending()),
            replays: requests::Replays::new(),
            owed: Default::default(),
            gather: Gather::open(tick, one.seq),
            pending: [Delivery::detached(first)].into(),
            running: None,
            retiring: false,
            cfg,
        };
        let state = RunState {
            rules: scheduled(),
            ..Default::default()
        };
        seat.survey(&bus, &state).await.unwrap();
        let here = |seat: &SeatRt| -> Vec<String> {
            let notes = seat.pending.iter().filter_map(|d| d.message.as_ref().ok());
            notes.map(|msg| msg.env.id.clone()).collect()
        };
        assert_eq!(here(&seat), ["one", "two"]);
        assert_eq!(seat.gather.seen, two.seq);
        // The end of the stream looks as another hole does, so more can be behind it.
        assert!(!seat.gather.met);
        p.clock.advance(chrono::Duration::seconds(1));
        let later = send("elsewhere", "later").await;
        seat.survey(&bus, &state).await.unwrap();
        assert!(!seat.gather.met, "it is read again at the next beat");
        p.clock.advance(tuning::beat());
        seat.survey(&bus, &state).await.unwrap();
        assert!(seat.gather.met);
        assert_eq!(here(&seat), ["one", "two"]);
        // A note from after the tick is as good where the inbox itself gave it.
        let read = unread(&bus, later.seq, 0, tick).await.unwrap();
        assert!(read.met && read.notes.is_empty());
        // Its own delivery is the same note, and no second one.
        let own = bus.hub.fetch("two").await.unwrap().unwrap();
        seat.on_delivery(&bus, Delivery::detached(own))
            .await
            .unwrap();
        assert_eq!(here(&seat), ["one", "two"]);
    }

    /// The lines of one turn can be of the workers of several repositories.
    #[test]
    fn a_turn_is_about_the_repository_that_all_its_notes_name() {
        let cfg = SeatConfig {
            name: "architect".into(),
            role: "architect".into(),
            binding: json!({"host":"first"}),
            text: String::new(),
        };
        let of = |id: &str, repo: Option<&str>| {
            let mut msg = lines(id, "2026-12-25T01:00:00Z");
            msg.env.about = repo.map(|repo| kit::About {
                repo: Some(repo.into()),
                ..Default::default()
            });
            msg
        };
        let demo = Some("demo");
        for (repos, expected) in [
            ([demo, demo, demo], json!({"repo":"demo"})),
            ([demo, Some("other"), demo], Value::Null),
            ([demo, demo, None], Value::Null),
            ([None, demo, demo], Value::Null),
        ] {
            let [first, second, third] = repos;
            let now = at("2026-12-25T02:00:00Z");
            let mut job = Job::new(&cfg, &Value::Null, 1, &of("a", first), 1, now);
            for (id, repo) in [("b", second), ("c", third)] {
                let msg = of(id, repo);
                job.add(&cfg, &msg, completion::note_row(&msg, 1));
            }
            assert_eq!(job.turn["about"], expected, "{repos:?}");
            // The second one was dropped or moved as the turn began.
            job.trim(&["b".into()]);
            let left = (first == third && first.is_some()).then(|| json!({"repo":"demo"}));
            assert_eq!(job.turn.get("about"), left.as_ref(), "{repos:?}");
        }
    }

    /// The seat with its document on the hub, as the bridge of the host `first` serves it.
    struct Rig {
        hub: kit::hub::memory::MemoryHub,
        clock: kit::ScriptedClock,
        bus: Bus,
        seat: SeatRt,
        _dir: tempfile::TempDir,
    }

    impl Rig {
        async fn new(mut value: Value) -> Self {
            let p = Player::new(&["../../contracts".into()]).unwrap();
            let bus = Bus {
                hub: p.connect("bridge.first"),
                contracts: Arc::new(Mutex::new(p.contracts)),
                publications: Default::default(),
                bound: Default::default(),
                senders: Default::default(),
                link: None,
            };
            let cfg = SeatConfig {
                name: "architect".into(),
                role: "architect".into(),
                binding: json!({"host":"first","account":"login","runtime":"codex",
                    "family":"gpt","model":"model-a"}),
                text: String::new(),
            };
            value["seat"] = cfg.seat();
            value["serving"] = json!("first");
            let name = seat::document("architect");
            let revision = bus.hub.doc_create(&name, value.clone()).await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let seat = SeatRt {
                unread: Default::default(),
                ends: Default::default(),
                held: None,
                keeper: None,
                renewed: false,
                done: None,
                known: Default::default(),
                desk: Default::default(),
                _lock: lock::SeatLocks::default()
                    .serve(dir.path(), "architect")
                    .unwrap()
                    .unwrap(),
                activity: Activity::default(),
                said: None,
                doc: Arc::new(tokio::sync::Mutex::new(Record {
                    name,
                    revision: Some(revision),
                    value,
                    lease: None,
                    writing: None,
                })),
                topics: BTreeMap::new(),
                inbox: Box::pin(futures::stream::pending()),
                replays: requests::Replays::new(),
                owed: Default::default(),
                gather: Gather::open(p.clock.now(), 0),
                pending: VecDeque::new(),
                running: None,
                retiring: false,
                cfg,
            };
            Self {
                hub: p.hub,
                clock: p.clock,
                bus,
                seat,
                _dir: dir,
            }
        }

        fn running(&mut self, id: &str, decision: mpsc::Sender<Value>) {
            self.seat.running = Some(RunningTurn {
                id: id.into(),
                job: id.into(),
                delivery: None,
                more: Vec::new(),
                topic: None,
                claims: None,
                login: Value::Null,
                moved: false,
                decision,
                warning: Default::default(),
                ending: false,
            });
        }

        async fn turn(&self) -> Value {
            let name = seat::document("architect");
            let doc = self.bus.hub.doc_get(&name).await.unwrap().unwrap();
            doc.value["turn"].clone()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_seat_must_reclaim_the_revision_it_read() {
        for (step, taken) in [("get", false), ("get", true), ("wrote", true)] {
            let mut rig = Rig::new(json!({})).await;
            let name = seat::document("architect");
            let error = seat::check(&rig.bus, "architect", None, &json!({})).unwrap_err();
            rig.seat.held = Some(error.downcast().unwrap());
            let hub = &rig.bus.hub;
            let old = hub.doc_get(&name).await.unwrap().unwrap();
            let gate = rig.hub.gate(&format!("{step}:{name}"));
            let delay = async {
                gate.reached().await;
                rig.clock.advance(activity::GAP);
                if taken {
                    let other = json!({"seat":old.value["seat"],"serving":"second"});
                    let live = hub.doc_get(&name).await.unwrap().unwrap();
                    hub.doc_update(&name, other, live.revision).await.unwrap();
                }
                gate.open();
            };
            let (result, ()) = tokio::join!(rig.seat.look_again(&rig.bus), delay);
            assert!(result.unwrap());
            assert_eq!(rig.seat.held.is_some(), taken);
            let live = hub.doc_get(&name).await.unwrap().unwrap();
            assert!(live.revision > old.revision);
            assert_eq!(
                live.value["serving"],
                if taken { "second" } else { "first" }
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_slow_claims_leave_a_held_seat_for_the_next_pass() {
        let mut rig = Rig::new(json!({})).await;
        let error = seat::check(&rig.bus, "architect", None, &json!({})).unwrap_err();
        rig.seat.held = Some(error.downcast().unwrap());
        let point = format!("wrote:{}", seat::document("architect"));
        let writes = [rig.hub.gate(&point), rig.hub.gate(&point)];
        let delay = async {
            for write in writes {
                write.reached().await;
                rig.clock.advance(chrono::Duration::seconds(61));
                write.open();
            }
        };
        let (result, ()) = tokio::join!(rig.seat.look_again(&rig.bus), delay);
        assert!(result.unwrap());
        assert!(rig.seat.held.is_some());
        assert!(rig.seat.look_again(&rig.bus).await.unwrap());
        assert!(rig.seat.held.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn replay_accepts_only_the_holders_renewals_during_both_journal_reads() {
        for replaced in [false, true] {
            let mut rig = Rig::new(json!({"events":[{"id":"pending"}]})).await;
            let link = outage::Link::new(rig.bus.hub.clone(), Default::default());
            link.serves();
            rig.bus.link = Some(link);
            rig.seat.keep(&rig.bus, rig.clock.now()).await.unwrap();
            let doc = rig.bus.record(&rig.seat.doc).await.unwrap();
            let journal = "get:doc.bridge.recovery.architect";
            let proposal = rig.hub.gate(journal);
            let confirmation = rig.hub.gate(journal);
            let renew = async {
                for (gate, replace) in [(&proposal, false), (&confirmation, replaced)] {
                    gate.reached().await;
                    let wrote = rig.hub.gate(&format!("wrote:{}", doc.name));
                    rig.clock.advance(tuning::beat());
                    wrote.reached().await;
                    wrote.open();
                    if replace {
                        let live = rig.bus.hub.doc_get(&doc.name).await.unwrap().unwrap();
                        // Even an identical value at a foreign revision is not ours.
                        rig.bus
                            .hub
                            .doc_update(&doc.name, live.value, live.revision)
                            .await
                            .unwrap();
                    }
                    gate.open();
                }
            };
            let (result, ()) = tokio::join!(recovery::authorize(&rig.bus, &doc, "pending"), renew);
            assert_eq!(result.is_ok(), !replaced, "{result:?}");
            let journal = recovery::read(&rig.bus, &doc.name).await.unwrap();
            assert_eq!(journal.attempts.contains_key("pending"), !replaced);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_claim_answered_after_takeover_cannot_authorize_a_start() {
        let turn = json!({"id":"20261225T020000Z-first-architect-1","started_at":"20261225T020000Z",
            "notes":["one"],"end_id":"end"});
        let mut rig = Rig::new(json!({"turn":turn})).await;
        let link = outage::Link::new(rig.bus.hub.clone(), Default::default());
        link.serves();
        link.runs(true);
        rig.bus.link = Some(link);
        rig.seat.keep(&rig.bus, rig.clock.now()).await.unwrap();
        let mut doc = rig.bus.record(&rig.seat.doc).await.unwrap();
        let key = dispatch::note_key("one");
        let note = json!({"seat":doc.value["seat"],"note":"one","seq":1});
        let at = Some(rig.bus.hub.doc_create(&key, note.clone()).await.unwrap());
        let gate = rig.hub.gate(&format!("wrote:{key}"));
        let claim = Claim { key, note, at };
        let write = claim.write(&rig.bus, &turn);
        tokio::pin!(write);
        assert!(futures::poll!(&mut write).is_pending());
        gate.reached().await;
        // Resume admission before the independent task gets its next poll.
        rig.clock
            .advance(activity::GAP + chrono::Duration::seconds(1));
        let other = json!({"seat":doc.value["seat"],"serving":"other"});
        let old = doc.revision.unwrap();
        rig.bus.hub.doc_update(&doc.name, other, old).await.unwrap();
        gate.open();
        assert!(write.await.unwrap());
        let error = doc.before_start(&rig.bus).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<kit::HubError>(),
            Some(kit::HubError::Conflict { .. })
        ));
        assert!(rig.seat.running.is_none());
    }

    /// Even a successful renewal can have lost its lease by the time the reply comes.
    #[tokio::test(start_paused = true)]
    async fn a_late_renewal_keeps_the_turn_only_at_its_own_revision() {
        for taken in [false, true] {
            let id = "20261225T020000Z-first-architect-1";
            let mut rig = Rig::new(json!({"turn":{"id":id,"started_at":"20261225T020000Z",
                "notes":["one"],"end_id":"end","start":{"role":"architect",
                "notes":[{"id":"one","kind":"distil"}]}}}))
            .await;
            let (decision, mut lines) = mpsc::channel(1);
            rig.running(id, decision);
            let link = outage::Link::new(rig.bus.hub.clone(), Default::default());
            link.serves();
            rig.bus.link = Some(link.clone());
            let name = seat::document("architect");
            let gate = rig.hub.gate(&format!("wrote:{name}"));
            let now = rig.clock.now();
            rig.seat.keep(&rig.bus, now).await.unwrap();
            rig.clock.advance(tuning::beat());
            gate.reached().await;
            link.runs(true);
            rig.clock
                .advance(activity::GAP + chrono::Duration::seconds(1));
            let doc = rig.bus.hub.doc_get(&name).await.unwrap().unwrap();
            let before = doc.revision;
            if taken {
                let other = json!({"seat":doc.value["seat"],"serving":"other"});
                seat::check(&rig.bus, "architect", None, &other).unwrap();
                rig.bus.hub.doc_update(&name, other, before).await.unwrap();
            }
            let mut active = link.renewals().subscribe();
            gate.open();
            active.wait_for(|n| *n == 0).await.unwrap();
            let live = rig.bus.hub.doc_get(&name).await.unwrap().unwrap();
            if taken {
                assert_eq!(live.value["serving"], "other");
                assert!(matches!(
                    futures::FutureExt::now_or_never(link.ended()),
                    Some(kit::HubError::Conflict { .. })
                ));
            } else {
                assert!(live.revision > before);
                assert_eq!(live.value["turn"]["id"], id);
                assert_eq!(rig.seat.running.as_ref().unwrap().id, id);
                assert!(matches!(
                    lines.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
            }
        }
    }

    /// The hub answers neither the write nor the look at what became of it, and did not make
    /// it. The turn hears of its end only once that is kept.
    #[tokio::test(start_paused = true)]
    async fn an_end_that_may_be_kept_waits_until_it_is() {
        for start in [
            json!({"role":"architect","notes":[{"id":"one","kind":"distil"}]}),
            json!({"role":deputy::ROLE,"notes":[{"id":"one","kind":"said"}]}),
        ] {
            let id = "20261225T020000Z-first-architect-1";
            let mut rig = Rig::new(json!({"turn":{"id":id,"started_at":"20261225T020000Z",
                "notes":["one"],"end_id":"end","start":start}}))
            .await;
            let (decision, mut lines) = mpsc::channel(4);
            rig.running(id, decision);
            let end = json!({"decision":{"action":"end"},"reason":"enough"});
            let decide = |seat: &SeatRt| {
                let run = seat.running.as_ref().unwrap();
                run.decide(&end, "operator").map_err(|reply| reply.state)
            };
            let name = seat::document("architect");
            // Also asked again it is not done, as nothing is kept yet.
            for _ in 0..2 {
                let decided = decide(&rig.seat).ok().unwrap();
                for _ in 0..3 {
                    rig.hub.cut(&name, 0);
                }
                let reply = rig.seat.keep_end(&rig.bus, decided, "operator").await;
                assert_eq!(reply.unwrap().state, kit::State::Refused);
                assert!(rig.turn().await.get(ENDED_BY).is_none());
                assert!(lines.try_recv().is_err());
            }
            assert!(decide(&rig.seat).is_ok());
            // What is left of the outage passes with the beats.
            for _ in 0..6 {
                rig.seat.settle_end(&rig.bus).await;
            }
            let kept = rig.turn().await.get(ENDED_BY).is_some();
            assert_eq!(lines.try_recv().is_ok(), kept);
            let done = decide(&rig.seat).err();
            assert_eq!(done, kept.then_some(kit::State::Done));
            assert!(kept);
        }
    }

    /// hgl-ai#7576: a control seat's turn that never ran, with the hub gone at any write of it.
    /// Its notes are open with their overrides, and one that ran again does so still.
    #[tokio::test(start_paused = true)]
    async fn a_turn_that_never_ran_is_given_back_whole() {
        let id = "20261225T020000Z-first-architect-1";
        let name = seat::document("architect");
        let (key, ask) = (
            dispatch::note_key("one"),
            json!({"id":"ask-a","kind":"question"}),
        );
        let deliver = json!([{"way":"deliver","request":"r1","at":"20261225T010000Z"}]);
        let row = json!({"notes":["one"],"turn":"20261225T010000Z-first-architect-0"});
        for again in [None, Some(row)] {
            for (cut, writes) in [(&name, 0), (&key, 0), (&name, 1), (&name, 9)] {
                if again.is_some() && cut == &key {
                    continue;
                }
                let turn = json!({"id":id,"started_at":"20261225T020000Z","notes":["one"],
                    "end_id":"end","start":{"role":"architect","notes":[{"id":"one",
                    "kind":"distil"}]}});
                let mut rig = Rig::new(json!({"asks":[],"turn":turn})).await;
                let by = again
                    .as_ref()
                    .map_or(id, |row| row["turn"].as_str().unwrap());
                let done = changed_row(&deliver);
                let note = json!({"seat":rig.seat.cfg.seat(),"note":"one","seq":1,
                    "overrides":done,"end":{"kind":"turn","turn":by,"at":"20261225T020000Z"}});
                rig.bus.hub.doc_create(&key, note.clone()).await.unwrap();
                let mut undo = give_back::Undo {
                    asks: vec![ask.clone()],
                    again: again.clone(),
                    ..Default::default()
                };
                if again.is_none() {
                    undo.note("one", &json!({"overrides":deliver}));
                }
                rig.seat.running = Some(RunningTurn {
                    id: id.into(),
                    job: id.into(),
                    delivery: Some(Delivery::detached(lines("one", "2026-12-25T01:00:00Z"))),
                    more: Vec::new(),
                    topic: None,
                    claims: None,
                    login: Value::Null,
                    moved: false,
                    decision: mpsc::channel(1).0,
                    warning: Default::default(),
                    ending: false,
                });
                rig.hub.cut(cut, writes);
                let done = rig
                    .seat
                    .finish(&rig.bus, Ok(TurnOut::unstarted(undo)))
                    .await;
                assert_eq!(done.is_ok(), writes == 9, "{cut} {writes}");
                // The seat waits again before a note of it is open.
                let doc = rig.bus.hub.doc_get(&name).await.unwrap().unwrap().value;
                let waits = doc["asks"] == json!([ask]);
                assert_eq!(waits, (cut, writes) != (&name, 0), "{cut} {writes}");
                while rig.seat.done.is_some() {
                    let _ = rig.seat.end(&rig.bus).await;
                }
                assert_eq!(rig.seat.pending.len(), 1, "{cut} {writes}");
                let doc = rig.bus.hub.doc_get(&name).await.unwrap().unwrap().value;
                assert_eq!(doc["asks"], json!([ask]));
                assert!(doc.get("turn").is_none() && doc.get("turns").is_none());
                assert_eq!(
                    doc.get("again"),
                    again.clone().map(|row| json!([row])).as_ref()
                );
                let left = rig.bus.hub.doc_get(&key).await.unwrap().unwrap().value;
                if again.is_some() {
                    assert_eq!(left, note);
                } else {
                    assert_eq!(left["overrides"], deliver);
                    assert!(left.get("end").is_none());
                }
                let mut stored = rig.hub.stored().into_iter();
                assert!(stored.all(|s| !s.subject.starts_with("evt.")));
            }
        }
    }

    fn changed_row(rows: &Value) -> Value {
        let mut rows = rows.clone();
        rows[0]["outcome"] = json!("done");
        rows
    }

    /// A note had no room, and has it since the ways are shorter. The ticks come faster than
    /// an inbox is quiet for a beat.
    #[tokio::test(start_paused = true)]
    async fn a_note_that_has_room_again_waits_no_longer_than_another() {
        let mut rig = Rig::new(json!({})).await;
        let start = rig.clock.now();
        let text = |at: Time| at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        let body = json!({"layer":"core","from":"x".repeat(MAX_REQUEST_BYTES - 8000),
            "lines":[{"line":"Once.","rests_on":"WRK-1"}]});
        let large = message(NOTE, "large", 1, &text(start), body);
        rig.seat
            .pending
            .push_back(Delivery::detached(large.clone()));
        let way = json!({"text":"x".repeat(200),"roles":["architect"]});
        let ways = (0..60).map(|n| (format!("way-{n}"), way.clone()));
        let mut state = RunState {
            rules: scheduled(),
            ..Default::default()
        };
        state.rules["ways"] = json!(ways.collect::<BTreeMap<_, _>>());
        rig.seat.known.because("large", "no room".into());
        let other = rig.hub.connect("bridge.second");
        let mut begun = None;
        for n in 1..=8 {
            rig.clock.advance(chrono::Duration::seconds(10));
            let now = rig.clock.now();
            let id = format!("tick-{n}");
            let tick = message(TICK, &id, n, &text(now), json!({}));
            let tick = Delivery::detached(tick);
            rig.seat.ticked(&rig.bus, tick).await.unwrap();
            if n == 3 {
                state.rules["ways"] = json!({});
            }
            rig.seat.survey(&rig.bus, &state).await.unwrap();
            assert_eq!(rig.seat.known.stuck(&large), n < 3, "{n}");
            if n >= 3 && begun.is_none() && rig.seat.gather.whole(now) {
                begun = Some(n);
            }
            rig.clock.advance(chrono::Duration::milliseconds(1));
            let note = Draft::new("note.assign", json!({})).id(format!("other-{n}"));
            other.send_note("elsewhere", note).await.unwrap();
        }
        assert_eq!(begun, Some(6));
    }

    /// The hole is longer than what one pass reads of it.
    #[tokio::test(start_paused = true)]
    async fn a_long_hole_in_the_stream_is_read_over_in_parts() {
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let hub = p.hub.connect("bridge.second");
        let send = async |id: &str| {
            let note = Draft::new(NOTE, json!({})).id(id);
            hub.send_note("architect", note).await.unwrap().place
        };
        let one = send("one").await;
        for n in 0..STRETCH * EMPTY as u64 + 76 {
            p.hub.remove(&send(&format!("gone-{n}")).await);
        }
        let two = send("two").await;
        p.clock.advance(chrono::Duration::seconds(1));
        let tick = p.clock.now();
        p.clock.advance(chrono::Duration::seconds(1));
        send("later").await;

        let read = unread(&bus, one.seq, 0, tick).await.unwrap();
        assert!(read.empty && !read.met && read.notes.is_empty());
        assert_eq!(read.through, one.seq);
        let read = unread(&bus, read.through, read.next, tick).await.unwrap();
        assert!(read.met);
        assert_eq!(read.through, two.seq);
        assert_eq!(read.notes.len(), 1);
    }

    /// Topics or ways have grown since the first turn. No override drops such a note.
    #[test]
    fn a_second_turn_with_less_room_goes_without_the_topics_or_says_what_helps() {
        let cfg = SeatConfig {
            name: "architect".into(),
            role: "architect".into(),
            binding: json!({"host":"first","account":"login","runtime":"codex","family":"gpt",
                "model":"model-a"}),
            text: String::new(),
        };
        let text = "x".repeat(MAX_REQUEST_BYTES - 4000);
        let body = json!({"layer":"core","from":text,
            "lines":[{"line":"Once.","rests_on":"WRK-1"}]});
        let msg = message(NOTE, "one", 1, "2026-12-25T01:00:00Z", body);
        let now = at("2026-12-25T02:00:00Z");
        let topic = json!({"kind":"topic","name":"architect","repo":"demo","issue":12});
        let value = json!({"topics":vec![topic; 100]});
        let mut state = RunState::default();
        let full = job(&cfg, &value, &state, (&msg, 1), None, now).unwrap();
        let why = too_large(&full, false).unwrap().unwrap();
        assert!(why.contains("only a drop"), "{why}");
        let second = job(&cfg, &value, &state, (&msg, 1), Some(0), now).unwrap();
        assert!(second.request.get("topics").is_none());
        assert_eq!(too_large(&second, true).unwrap(), None);

        // Two notes that fit together without the topics stay together.
        let half = "x".repeat(MAX_REQUEST_BYTES / 2 - 2000);
        let mut pending = VecDeque::new();
        for (seq, id) in [(1, "a"), (2, "b")] {
            let mut body = msg.body.clone();
            body["from"] = json!(half);
            let half = message(NOTE, id, seq, "2026-12-25T01:00:00Z", body);
            pending.push_back(Delivery::detached(half));
        }
        let first = pending[0].message.as_ref().unwrap();
        let of = (first, 1);
        let alone = job(&cfg, &value, &state, of, Some(0), now).unwrap();
        assert!(alone.request.get("topics").is_some());
        let row = json!({"notes":["a","b"],"turn":"t"});
        let other = beside(&pending, &row, "a").unwrap();
        let both = job(&cfg, &value, &state, of, Some(other), now).unwrap();
        assert!(both.request.get("topics").is_none());
        let sum = bytes(&both.request).unwrap() + other;
        assert!(sum <= MAX_REQUEST_BYTES, "{sum}");

        let way = json!({"text":"x".repeat(200),"roles":["architect"]});
        let ways = (0..60).map(|n| (format!("way-{n}"), way.clone()));
        state.rules = json!({"ways":ways.collect::<BTreeMap<_, _>>()});
        let second = job(&cfg, &value, &state, (&msg, 1), Some(0), now).unwrap();
        let why = too_large(&second, true).unwrap().unwrap();
        assert!(
            why.contains("ways of working") && !why.contains("drop"),
            "{why}"
        );
    }

    #[test]
    fn a_trimmed_turn_names_its_other_notes_alone() {
        let notice = |id: &str| json!({"note":id});
        let turn = json!({"notes":["a","b","c"],"notice":notice("a"),
            "more":[notice("b"),notice("c")],
            "start":{"notes":[{"id":"a"},{"id":"b"},{"id":"c"}]}});
        let mut two = turn.clone();
        trim(&mut two, &["a".into()]);
        assert_eq!(
            two,
            json!({"notes":["b","c"],"notice":notice("b"),"more":[notice("c")],
                "start":{"notes":[{"id":"b"},{"id":"c"}]}})
        );
        let mut one = turn;
        trim(&mut one, &["a".into(), "c".into()]);
        assert_eq!(
            one,
            json!({"notes":["b"],"notice":notice("b"),"start":{"notes":[{"id":"b"}]}})
        );
    }

    #[test]
    fn a_turn_runs_again_once_and_only_where_it_asked_the_forge_for_nothing() {
        let turn = json!({"id":"t","notes":["a","b"],
            "start":{"role":"architect","notes":[{"id":"a","kind":"distil"}]}});
        let failed = TurnOut::failed("crashed");
        assert_eq!(
            died(&turn, &failed),
            Some(json!({"notes":["a","b"],"turn":"t"}))
        );
        assert!(died(&turn, &TurnOut::failed("controller-ended")).is_none());
        let mut clean = TurnOut::failed("crashed");
        (clean.outcome, clean.ending) = ("clean".into(), None);
        assert!(died(&turn, &clean).is_none());
        for (key, value) in [
            (ENDED_BY, json!("operator")),
            ("again", json!({"notes":["a","b"],"turn":"s"})),
            ("spoke", json!(["write"])),
            ("binding", json!(1)),
        ] {
            let mut other = turn.clone();
            other[key] = value;
            assert!(died(&other, &failed).is_none(), "{key}");
        }
        let mut other = turn.clone();
        other["start"]["notes"][0]["kind"] = json!("assign");
        assert!(died(&other, &failed).is_none());
        assert!(!ended_before(&turn));
        assert!(!ended_before(&json!({"again":"note"})));
        assert!(ended_before(&json!({"again":{"notes":["a"],"turn":"s"}})));
        assert!(ended_before(&json!({"again":{"note":"a","turn":"s"}})));
    }

    /// A turn takes 50 notes at most, and fewer where its request would pass the limit. The
    /// order is kept: a small note behind one with no room waits with it.
    #[tokio::test(start_paused = true)]
    async fn a_turn_takes_the_oldest_notes_that_it_has_room_for() {
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let cfg = SeatConfig {
            name: "architect".into(),
            role: "architect".into(),
            binding: json!({"host":"first","account":"login","runtime":"codex","family":"gpt",
                "model":"model-a"}),
            text: String::new(),
        };
        let value = json!({"gathered":{"tick":"t","at":"2026-12-25T02:00:00Z"}});
        let due = Due::of("architect", &scheduled(), &value);
        let part = MAX_REQUEST_BYTES * 2 / 5;
        for (sizes, expected) in [
            (vec![10; 60], (0..50).collect::<Vec<usize>>()),
            (vec![part, part, part, 10], vec![0, 1]),
            // One that has no room in any request is passed over.
            (vec![10, MAX_REQUEST_BYTES, 10], vec![0, 2]),
        ] {
            let taken = expected.len();
            let mut pending = VecDeque::new();
            for (n, size) in sizes.iter().enumerate() {
                let body = json!({"layer":"core","from":"x".repeat(*size),
                    "lines":[{"line":"Drain once.","rests_on":"WRK-1"}]});
                let seq = n as u64 + 1;
                let taken = "2026-12-25T01:00:00Z";
                let mut msg = message(NOTE, &format!("n-{n}"), seq, taken, body);
                msg.env.to = Some("architect".into());
                pending.push_back(Delivery::detached(msg));
            }
            let first = pending.pop_front().unwrap();
            let msg = first.message.as_ref().unwrap();
            let now = bus.hub.clock().now();
            let mut job = Job::new(&cfg, &Value::Null, 1, msg, 1, now);
            assert_eq!(too_large(&job, false).unwrap(), None);
            let known = passed::Known::default();
            let more = others(&bus, &cfg, &known, &mut pending, &mut job, &due, None)
                .await
                .unwrap();
            assert_eq!(more.len() + 1, taken);
            assert_eq!(pending.len(), sizes.len() - taken);
            let expected: Vec<_> = expected.iter().map(|n| format!("n-{n}")).collect();
            assert_eq!(ids(&job.turn), expected);
            assert_eq!(list(&job.request, "notes").len(), taken);
            assert_eq!(list(&job.turn["start"], "notes").len(), taken);
            let bytes = serde_json::to_vec(&job.request).unwrap().len();
            assert!(bytes <= MAX_REQUEST_BYTES, "{bytes}");
            requeue(&mut pending, first, more);
            let places: Vec<_> = pending.iter().map(|d| d.place().seq).collect();
            assert!(places.is_sorted() && places.len() == sizes.len());
        }
    }
}
