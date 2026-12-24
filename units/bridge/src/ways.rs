//! The unit's ways out (design/v3/3-contracts.md, "The way out"): what
//! `req.bridge.override` does to one named note, tree or task. The kit claims
//! the request, records it and answers it. A way is asked again under its
//! request's id until it is done or refused, so each finds its own write.
//!
//! A note's way is a write of the note's document at the revision that the
//! operator read. `drop` and `move` need no more, so any bridge does them.
//! `deliver` leaves a row that the seat's own bridge acts on ([`passed`]).
use super::*;
use accounts::{Adaptor, Fault, Program, Said};
use bindings::list;
use kit::{
    About, HubError, Override, WayOutcome,
    hub::Seat,
    way::{Aside, At, Changed},
};

pub(super) const DELIVER: &str = "deliver";
pub(super) const READY: &str = "ready";
pub(super) const DROP: &str = "drop";
pub(super) const MOVE: &str = "move";
pub(super) const TREE_REMOVE: &str = "tree-remove";
pub(super) const TREE_SET_BRANCH: &str = "tree-set-branch";
pub(super) const TURNS: &str = "turns";
const ASIDE: &str = "doc.bridge.aside.";
pub(super) const WAYS: [&str; 7] = [
    DELIVER,
    READY,
    DROP,
    MOVE,
    TREE_REMOVE,
    TREE_SET_BRANCH,
    TURNS,
];

/// The note that a `move` sends. It has no body: the first note's document says all.
pub(super) const MOVED: &str = "note.moved";

/// The exit code and the result of `hgl-ai tree`, given its words.
pub type PlayedTree = Arc<dyn Fn(&[&str]) -> (i32, Value) + Send + Sync>;

struct ScriptedTree(PlayedTree);

#[async_trait::async_trait]
impl Adaptor for ScriptedTree {
    async fn ask(&self, words: &[&str]) -> std::result::Result<Said, Fault> {
        let (exit, result) = (self.0)(words);
        Ok(Said { exit, result })
    }
}

/// Whether a note's document that names `seat` is for `name` to take. A control
/// seat takes its topics' notes.
pub(super) fn ours(name: &str, seat: &Value) -> bool {
    let (Ok(own), Ok(to)) = (
        seat::parts(name),
        serde_json::from_value::<Seat>(seat.clone()),
    ) else {
        return false;
    };
    takes(&own, &to)
}

fn takes(own: &Seat, to: &Seat) -> bool {
    let desk = match own {
        Seat::Worker { .. } => return own == to,
        Seat::Topic { .. } if matches!(to, Seat::Topic { .. }) => return own == to,
        Seat::Topic { name, .. } | Seat::Control { name } => name,
    };
    matches!(to, Seat::Control { name } | Seat::Topic { name, .. } if name == desk)
}

/// The seat that a note's document names where `name` takes it: the one that
/// the note is addressed to, or, for a note that was moved here, this one.
pub(super) fn addressee(name: &str, msg: &Message) -> Result<Seat> {
    let own = seat::parts(name)?;
    Ok(match msg.env.recipient() {
        Some(to) if takes(&own, &to) => to,
        _ => match own {
            Seat::Topic { name, .. } => Seat::Control { name },
            own => own,
        },
    })
}

/// The row that the override `request` wrote in a note's document.
fn row<'a>(note: &'a Value, request: &str) -> Option<&'a Value> {
    list(note, "overrides")
        .iter()
        .find(|r| r["request"] == request)
}

/// Whether a `deliver` waits for the note's turn.
pub(super) fn delivers(note: &Value) -> bool {
    note.get("end").is_none()
        && list(note, "overrides")
            .iter()
            .any(|r| r["way"] == DELIVER && r.get("outcome").is_none())
}

/// Decide each `deliver` that waits.
pub(super) fn settle(note: &mut Value, outcome: &str) {
    let rows = note.get_mut("overrides").and_then(Value::as_array_mut);
    for row in rows.into_iter().flatten() {
        if row["way"] == DELIVER && row.get("outcome").is_none() {
            row["outcome"] = json!(outcome);
        }
    }
}

/// What a note that was moved away does to the waits of one seat's document.
pub(super) enum Release {
    /// None of them is proven to be answered by it. Such a wait goes on.
    Nothing,
    /// Not known yet, or a send of the ask is being published.
    Later,
    /// The document without that wait, and the ask's id.
    Ends(Value, Value),
}

/// Judge the waits of the seat document `name` by the note `msg`, which went to
/// another seat, with the proof that its admission would need here.
pub(super) async fn release(
    bus: &Bus,
    name: &str,
    value: &Value,
    msg: &Message,
) -> Result<Release> {
    for ask in list(value, "asks") {
        match replies::prove(bus, value, ask, msg).await {
            Ok(None) => continue,
            Ok(Some(_)) => {}
            Err(error) => {
                tracing::warn!("a moved reply to {name} is not proven: {error:#}");
                return Ok(Release::Later);
            }
        }
        let journal = dispatch::journal(bus, name, value).await?;
        if dispatch::publishing(&bus.senders, value, &journal, msg) {
            return Ok(Release::Later);
        }
        let (mut next, id) = (value.clone(), ask["id"].clone());
        // The reply is there, so the ask of a turn that still runs is over too.
        dispatch::retire(&mut next, |a| a["id"] == id);
        return Ok(Release::Ends(next, id));
    }
    Ok(Release::Nothing)
}

fn push(note: &mut Value, field: &str, row: Value) -> Result<()> {
    let fields = note.as_object_mut().context("invalid note document")?;
    let rows = fields.entry(field).or_insert(json!([]));
    rows.as_array_mut().context("invalid rows")?.push(row);
    Ok(())
}

fn refused(why: impl Into<String>) -> Result<Option<WayOutcome>> {
    Ok(Some(WayOutcome::Refused(why.into())))
}

fn done(changed: Changed) -> Result<Option<WayOutcome>> {
    Ok(Some(WayOutcome::Done(changed)))
}

/// A note as the hub holds it now, with its document.
struct Found {
    id: String,
    key: String,
    doc: Option<Doc>,
    /// The document is not by its contract, or is another note's.
    unread: bool,
    msg: Option<Message>,
}

impl Found {
    fn read(&self) -> Option<&Doc> {
        self.doc.as_ref().filter(|_| !self.unread)
    }

    /// The seat that has the note, and where its document says so.
    fn seat(&self) -> Result<Value> {
        match (self.read(), &self.msg) {
            (Some(doc), _) => Ok(doc.value["seat"].clone()),
            (None, Some(msg)) => Ok(json!(msg.env.recipient().context("no recipient")?)),
            (None, None) => anyhow::bail!("no such note"),
        }
    }

    /// The document as it is, or as it begins, which one that cannot be read does again.
    fn value(&self) -> Result<Value> {
        Ok(match (self.read(), &self.msg) {
            (Some(doc), _) => doc.value.clone(),
            (None, msg) => {
                let mut fresh = json!({"note":self.id,"seat":self.seat()?});
                if let Some(msg) = msg {
                    fresh["seq"] = json!(msg.place.seq);
                }
                fresh
            }
        })
    }

    fn at(&self) -> Option<Revision> {
        self.doc.as_ref().map(|d| d.revision)
    }
}

pub(super) struct Ways {
    bus: Bus,
    tree: Box<dyn Adaptor>,
    shown: tuning::Shown,
}

impl Ways {
    pub fn new(bus: &Bus, opts: &Options, shown: &tuning::Shown) -> Self {
        let tree: Box<dyn Adaptor> = match &opts.played_tree {
            Some(played) => Box::new(ScriptedTree(played.clone())),
            None => Box::new(Program("hgl-ai".into(), vec!["tree".into()])),
        };
        Self {
            bus: bus.clone(),
            tree,
            shown: shown.clone(),
        }
    }

    /// None: not yet, or its outcome is not known. It is asked again.
    pub async fn go(&self, req: &Message, ov: &Override) -> Option<WayOutcome> {
        // The contract says what each way names.
        if self.bus.check("override.bridge.v1", &req.body).is_err() {
            return Some(WayOutcome::Refused(format!(
                "not a {} of override.bridge.v1: `hgl-ai bridge override` states it",
                ov.way
            )));
        }
        let went = match ov.way.as_str() {
            DELIVER | DROP | MOVE => self.note(req, ov).await,
            TREE_REMOVE | TREE_SET_BRANCH => self.tree(req, ov).await,
            TURNS => self.turns(ov).await,
            // hgl-ai#4378: roles refuses a turn with an override.
            _ => refused(
                "roles runs no such turn yet (hgl-ai#4378): \
                 ask the release test again with `hgl-ai test`",
            ),
        };
        went.unwrap_or_else(|error| {
            tracing::warn!("override {} is asked again: {error:#}", req.env.id);
            None
        })
    }

    async fn find(&self, id: &str) -> Result<Found> {
        let key = dispatch::note_key(id);
        let doc = self.bus.hub.doc_get(&key).await?;
        let unread = doc
            .as_ref()
            .is_some_and(|doc| !passed::readable(&self.bus, id, &doc.value));
        let msg = self.bus.hub.fetch(id).await?;
        Ok(Found {
            id: id.into(),
            key,
            doc,
            unread,
            msg: msg.filter(|m| m.env.kind.starts_with("note.")),
        })
    }

    async fn note(&self, req: &Message, ov: &Override) -> Result<Option<WayOutcome>> {
        let id = ov.item.id.as_deref().context("no note")?;
        let request = req.env.id.as_str();
        loop {
            let found = self.find(id).await?;
            if let Some(doc) = found.read()
                && row(&doc.value, request).is_some()
            {
                return self.written(req, ov, &found).await;
            }
            if let Some(why) = self.stands_off(&found, ov) {
                return refused(why);
            }
            let next = match ov.way.as_str() {
                DELIVER => self.deliver(request, &found).await?,
                DROP => self.drop(request, &found).await?,
                _ => self.move_to(request, ov, &found).await?,
            };
            let next = match next {
                Ok(next) => next,
                Err(why) => return refused(why),
            };
            self.bus.check("doc.bridge.note.v1", &next)?;
            match self.bus.put(&found.key, next, found.at()).await {
                // Read again: the revision that the operator named is gone.
                Err(HubError::Conflict { .. }) | Ok(_) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Why the note is not as the operator read it, or waits no longer.
    fn stands_off(&self, found: &Found, ov: &Override) -> Option<String> {
        let id = &found.id;
        if found.doc.is_none() && found.msg.is_none() {
            return Some(format!("no note {id} is on the hub"));
        }
        if let Some(msg) = &found.msg
            && msg.env.kind == MOVED
        {
            let first = msg.env.about.as_ref().and_then(|a| a.note.as_deref());
            return Some(format!(
                "{id} only says that a note was moved: name the note itself, {}",
                first.unwrap_or("which it does not name")
            ));
        }
        if found.unread && (ov.way != DROP || found.msg.is_none()) {
            return Some(match &found.msg {
                Some(_) => format!(
                    "the document of {id} cannot be read: \
                     only `hgl-ai bridge override drop {id}` gets past it"
                ),
                None => format!(
                    "the document of {id} cannot be read and the hub holds the note no \
                     longer, so nothing waits for it"
                ),
            });
        }
        let end = found.read().and_then(|d| d.value.get("end"));
        if let Some(end) = end {
            return Some(match end["turn"].as_str() {
                Some(turn) => format!("{id} waits no longer: turn {turn} has it"),
                None => format!("{id} waits no longer: it was dropped"),
            });
        }
        let now = found.at().map(|r| r.0);
        let read = match ov.item.at {
            Some(At::Revision(r)) => Some(r),
            _ => None,
        };
        (now != read).then(|| {
            let now = now.map_or("none".into(), |r| r.to_string());
            format!("{id} changed since it was read: look again, it is now --at {now}")
        })
    }

    /// The seat's own bridge starts the turn, by the row that this leaves.
    async fn deliver(
        &self,
        request: &str,
        found: &Found,
    ) -> Result<std::result::Result<Value, String>> {
        let id = &found.id;
        if found.msg.is_none() {
            return Ok(Err(format!(
                "the hub holds {id} no longer, so no turn can have it: \
                 `hgl-ai bridge override drop {id}` gives it up"
            )));
        }
        let seat = found.seat()?;
        let to: Seat = serde_json::from_value(seat.clone())?;
        let served = match &to {
            Seat::Topic { name, .. } => seat::document(name),
            _ => seat::document(&seat::key(&to)?),
        };
        let served = self.bus.hub.doc_get(&served).await?;
        if served.is_none_or(|d| bindings::holder(&d.value).is_none()) {
            return Ok(Err(match to {
                Seat::Worker { .. } => format!(
                    "{} has no binding in force, so no bridge starts its turn: \
                     the coordinator binds it, or `hgl-ai bridge override move {id}`",
                    seat::key(&to)?
                ),
                _ => format!(
                    "no bridge serves {}: `hgl-ai bridge override move {id}`",
                    seat::key(&to)?
                ),
            }));
        }
        let mut next = found.value()?;
        push(
            &mut next,
            "overrides",
            json!({"request":request,"way":DELIVER}),
        )?;
        Ok(Ok(next))
    }

    /// The note is kept whole before its document says that it ended.
    async fn drop(
        &self,
        request: &str,
        found: &Found,
    ) -> Result<std::result::Result<Value, String>> {
        let mut next = found.value()?;
        settle(&mut next, "refused");
        next["end"] = json!({"kind":DROP,"request":request,
            "at":utc_stamp(self.bus.hub.clock().now())});
        if let Some(msg) = &found.msg {
            // With no `skip`, which `unskip` refuses.
            // A document that cannot be read is kept with it, as it was.
            let mut extra = serde_json::Map::new();
            if found.unread {
                extra.insert("document".into(), found.doc.as_ref().unwrap().value.clone());
            }
            let aside = Aside {
                message: msg.to_json(),
                place: msg.place.clone(),
                accepted_at: msg.accepted_at(),
                skip: None,
                unskip: None,
                extra,
            };
            let name = format!("{ASIDE}{}", found.id);
            match self
                .bus
                .hub
                .doc_create(&name, serde_json::to_value(aside)?)
                .await
            {
                // From a try before this one: the note is the same.
                Ok(_) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
            next["end"]["aside"] = json!(found.id);
        }
        push(
            &mut next,
            "overrides",
            json!({"request":request,"way":DROP,"outcome":"done"}),
        )?;
        Ok(Ok(next))
    }

    async fn move_to(
        &self,
        request: &str,
        ov: &Override,
        found: &Found,
    ) -> Result<std::result::Result<Value, String>> {
        let id = &found.id;
        let Some(msg) = &found.msg else {
            return Ok(Err(format!(
                "the hub holds {id} no longer, so no seat can take it: \
                 `hgl-ai bridge override drop {id}` gives it up"
            )));
        };
        if msg.env.sender == "coordinator" {
            return Ok(Err(format!(
                "which seat has a step is the coordinator's decision: \
                 `hgl-ai bridge override drop {id}`, then `hgl-ai coordinator override step`"
            )));
        }
        let to: Seat = serde_json::from_value(ov.value.clone().unwrap_or_default())?;
        let name = seat::key(&to)?;
        let from = found.seat()?;
        if from == json!(to) {
            return Ok(Err(format!("{id} is with {name} already")));
        }
        match &to {
            Seat::Worker { .. } if work::foreign(msg, &to) || dispatch::task(msg).is_null() => {
                return Ok(Err(format!(
                    "{name} is a worker of another task than {id}: \
                     name a control seat or a worker of its own task"
                )));
            }
            Seat::Control { name } => {
                let rules = self.bus.hub.doc_get(RULES).await?.context("no rules")?;
                if !list(&rules.value, "seat")
                    .iter()
                    .any(|r| r["name"] == *name)
                {
                    return Ok(Err(format!("the rules have no seat {name}")));
                }
            }
            _ => {}
        }
        let mut next = found.value()?;
        settle(&mut next, "refused");
        next["seat"] = json!(to);
        let at = utc_stamp(self.bus.hub.clock().now());
        push(
            &mut next,
            "moves",
            json!({"from":from,"to":to,"request":request,"at":at}),
        )?;
        push(
            &mut next,
            "overrides",
            json!({"request":request,"way":MOVE,"outcome":"done"}),
        )?;
        Ok(Ok(next))
    }

    /// What follows the way's own write, also when it is asked again.
    async fn written(
        &self,
        req: &Message,
        ov: &Override,
        found: &Found,
    ) -> Result<Option<WayOutcome>> {
        let request = req.env.id.as_str();
        let doc = found.doc.as_ref().context("no document")?;
        let (before, after) = change(&doc.value, request, ov.item.at);
        let last = list(&doc.value, "overrides")
            .last()
            .is_some_and(|r| r["request"] == request);
        let mut changed = Changed {
            before: Some(before),
            after: Some(after),
            revision: last.then_some(doc.revision.0),
            ..Default::default()
        };
        match ov.way.as_str() {
            DELIVER => {
                let own = row(&doc.value, request).unwrap();
                match own["outcome"].as_str() {
                    None => Ok(None),
                    Some("done") => {
                        let seat: Seat = serde_json::from_value(doc.value["seat"].clone())?;
                        changed.set_aside = vec![
                            format!("the dispatch hold of {}", seat::key(&seat)?),
                            format!("the allowance of the login of {}", seat::key(&seat)?),
                        ];
                        done(changed)
                    }
                    Some(_) => refused(match doc.value.get("end") {
                        None if list(&doc.value, "moves").is_empty() => format!(
                            "the seat's bridge answered stopped for a restart of its host, and \
                             starts no turn in this boot: restart it, then deliver {} anew",
                            found.id
                        ),
                        _ => format!("{} was moved or dropped before its turn", found.id),
                    }),
                }
            }
            DROP => {
                let seat = &doc.value["seat"];
                let msg = found.msg.as_ref();
                completion::given_up(&self.bus, (&found.id, msg), seat, request, &ov.reason)
                    .await?;
                changed.aside = doc.value["end"]["aside"].as_str().map(str::to_owned);
                if let Some(aside) = &changed.aside {
                    let kept = self.bus.hub.doc_get(&format!("{ASIDE}{aside}")).await?;
                    if let Some(was) = kept.as_ref().and_then(|k| k.value.get("document")) {
                        changed.before = Some(was.clone());
                    }
                }
                done(changed)
            }
            _ => {
                let row = list(&doc.value, "moves")
                    .iter()
                    .find(|m| m["request"] == request)
                    .context("no move")?;
                let msg = found.msg.as_ref().context("the moved note is gone")?;
                completion::moved(&self.bus, request, msg, &row["from"], &row["to"]).await?;
                self.tell(request, msg, &row["to"]).await?;
                let Some(ended) = self.release(request, found, row).await? else {
                    return Ok(None);
                };
                if let Some(ask) = ended {
                    let seat: Seat = serde_json::from_value(row["from"].clone())?;
                    changed.set_aside =
                        vec![format!("the wait of {} for {ask}", seat::key(&seat)?)];
                }
                done(changed)
            }
        }
    }

    /// Send the `moved` note, once for the request.
    async fn tell(&self, request: &str, msg: &Message, to: &Value) -> Result<()> {
        if let Some(sent) = self.bus.hub.fetch(request).await? {
            ensure!(
                sent.env.kind == MOVED,
                "the request's id is another message's"
            );
            return Ok(());
        }
        let of = msg.env.about.clone().unwrap_or_default();
        let draft = Draft::new(MOVED, Value::Null).id(request).about(About {
            repo: of.repo,
            issue: of.issue,
            note: Some(msg.env.id.clone()),
            ..Default::default()
        });
        let to: Seat = serde_json::from_value(to.clone())?;
        self.bus.hub.send_note_to(&to, draft).await?;
        Ok(())
    }

    /// Take the wait that the note is proven to answer from the first seat's
    /// list. None: not yet, and it is asked again. Else the ask, where the move
    /// ended a wait: the mark says so to a later try, which finds it gone.
    async fn release(
        &self,
        request: &str,
        found: &Found,
        row: &Value,
    ) -> Result<Option<Option<String>>> {
        let msg = found.msg.as_ref().context("the moved note is gone")?;
        if msg.env.about.as_ref().is_none_or(|a| a.ask.is_none()) {
            return Ok(Some(None));
        }
        let mark = format!("doc.bridge.move-way.{request}");
        let from: Seat = serde_json::from_value(row["from"].clone())?;
        let mut names = vec![seat::key(&from)?];
        if let Seat::Control { name } | Seat::Topic { name, .. } = &from {
            names.extend(topics::name(name, msg)?);
            names.push(name.clone());
        }
        names.dedup();
        // Moved back before this: the wait has its answer there again.
        let back = ours(&names[0], &found.seat()?);
        let mut later = false;
        for name in names.iter().filter(|_| !back) {
            later |= !self.release_at(&mark, name, msg).await?;
        }
        if later {
            return Ok(None);
        }
        let Some(mark) = self.bus.hub.doc_get(&mark).await? else {
            return Ok(Some(None));
        };
        // Its work was replaced since the mark: the wait goes on after all.
        let (ask, name) = (&mark.value["ask"], mark.value["seat"].as_str());
        let key = seat::document(name.context("no seat")?);
        let now = self.bus.hub.doc_get(&key).await?;
        let goes_on = now.is_some_and(|d| list(&d.value, "asks").iter().any(|a| a["id"] == *ask));
        Ok(Some(ask.as_str().filter(|_| !goes_on).map(str::to_owned)))
    }

    /// [`Ways::release`] in the document of one seat. False: not yet.
    async fn release_at(&self, mark: &str, name: &str, msg: &Message) -> Result<bool> {
        let key = seat::document(name);
        let marked = async |ask: &Value| match self
            .bus
            .hub
            .doc_create(mark, json!({"ask":ask,"seat":name}))
            .await
        {
            Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
            Err(e) => Err(e),
        };
        if seat::is_bound(name) {
            // Any bridge may write these, at the revision that it read.
            let record = self.bus.bound.open(name);
            let mut record = record.lock().await;
            loop {
                record.reload(&self.bus).await?;
                match release(&self.bus, &key, &record.value, msg).await? {
                    Release::Nothing => return Ok(true),
                    Release::Later => return Ok(false),
                    Release::Ends(next, ask) => {
                        marked(&ask).await?;
                        if record.save_if_current(&self.bus, next).await? {
                            return Ok(true);
                        }
                    }
                }
            }
        }
        let Some(doc) = self.bus.hub.doc_get(&key).await? else {
            return Ok(true);
        };
        let (next, ask) = match release(&self.bus, &key, &doc.value, msg).await? {
            Release::Nothing => return Ok(true),
            Release::Later => return Ok(false),
            Release::Ends(next, ask) => (next, ask),
        };
        marked(&ask).await?;
        // The bridge that holds the lease is the one writer. It ends the wait as
        // it finds the note moved ([`SeatRt::released`]).
        let now = self.bus.hub.clock().now();
        if doc.value.get("serving").is_some() && now - doc.created < activity::GAP {
            return Ok(false);
        }
        self.bus.check("doc.bridge.seat.v2", &next)?;
        self.bus.hub.doc_update(&key, next, doc.revision).await?;
        Ok(true)
    }

    /// Run **tree** on this host for the operator.
    async fn tree(&self, req: &Message, ov: &Override) -> Result<Option<WayOutcome>> {
        let own = self.bus.host()?;
        let key = ov.item.id.as_deref().context("no tree")?;
        let host = ov.item.extra["host"].as_str().context("no host")?;
        let named = key.split(['=', '.']).next().unwrap_or_default();
        if named != host {
            return refused(format!("{key} is no tree of {host}"));
        }
        if host != own {
            return refused(format!(
                "the tree is on {host}, and this is the bridge of {own}: \
                 `hgl-ai bridge override` asks the bridge of the tree's host"
            ));
        }
        if let Some(turn) = self.runs_in(key).await? {
            return refused(format!(
                "turn {turn} runs in {key}: ask again after its end"
            ));
        }
        // What a try cut short did is not known: then a tree that is gone was
        // removed by it.
        let mark = format!("doc.bridge.tree-way.{}", req.env.id);
        let again = match self
            .bus
            .hub
            .doc_create(&mark, json!({"way":ov.way,"tree":key}))
            .await
        {
            Ok(_) => false,
            Err(HubError::Conflict { .. }) => true,
            Err(e) => return Err(e.into()),
        };
        let words = match ov.way.as_str() {
            TREE_REMOVE => vec!["remove", key, "--salvage", "--json"],
            _ => {
                let branch = ov.value.as_ref().and_then(Value::as_str);
                let branch = branch.context("no branch")?;
                if branch.starts_with('-') {
                    return refused(format!("{branch:?} is no branch"));
                }
                vec!["set-branch", key, branch, "--json"]
            }
        };
        let clock = self.bus.hub.clock();
        let limit = self.shown.tuning().tree_limit_s;
        let until = clock.now() + chrono::Duration::seconds(limit.into());
        let said = tokio::select! {
            biased;
            said = self.tree.ask(&words) => said,
            () = clock.until(until) => return refused(format!(
                "`hgl-ai tree {}` gave no result in {limit} s ([bridge.tuning] tree_limit_s), \
                 and was stopped: look at `hgl-ai tree list`, then ask with a new id",
                words[0]
            )),
        };
        let said = match said {
            Ok(said) => said,
            Err(fault) => {
                return refused(format!("`hgl-ai tree {}` {}", words[0], fault.why));
            }
        };
        let removed = again && ov.way == TREE_REMOVE && said.result["code"] == "gone";
        if said.exit == 0 || removed {
            return done(Changed {
                before: Some(json!(ov.item)),
                after: Some(said.result),
                ..Default::default()
            });
        }
        refused(match said.result["error"].as_str() {
            Some(why) => why.to_owned(),
            None => format!("`hgl-ai tree {}` failed with exit {}", words[0], said.exit),
        })
    }

    /// The turn that a worker of the tree's task runs on this host.
    async fn runs_in(&self, key: &str) -> Result<Option<String>> {
        let host = self.bus.host()?;
        for name in self.bus.hub.doc_keys(seat::SEATS).await? {
            let Ok(seat) = seat::parts(seat::name_of(&name)) else {
                continue;
            };
            let Some(place) = seat::task_tree(&seat::task(&seat), host) else {
                continue;
            };
            if key != place && !key.starts_with(&format!("{place}=")) {
                continue;
            }
            let Some(doc) = self.bus.hub.doc_get(&name).await? else {
                continue;
            };
            if bindings::host(&doc.value) == Some(host)
                && let Some(turn) = doc.value["turn"]["id"].as_str()
            {
                return Ok(Some(turn.into()));
            }
        }
        Ok(None)
    }

    /// Publish the task's writing ends again, each as it is in its document.
    async fn turns(&self, ov: &Override) -> Result<Option<WayOutcome>> {
        let task = json!({"repo":ov.item.repo,"issue":ov.item.extra["issue"]});
        let mut found: Vec<(String, String, Value)> = Vec::new();
        for name in self.bus.hub.doc_keys(seat::SEATS).await? {
            let of = seat::parts(seat::name_of(&name)).map(|seat| seat::task(&seat));
            if of.ok().as_ref() != Some(&task) {
                continue;
            }
            let Some(doc) = self.bus.hub.doc_get(&name).await? else {
                continue;
            };
            for turn in list(&doc.value, "turns") {
                if turn["body"]["can_write"] != true {
                    continue;
                }
                for part in [Some(turn), turn["owed"].get("done")].into_iter().flatten() {
                    let id = part["id"].as_str().context("no end id")?;
                    let at = turn["body"]["started_at"].as_str().unwrap_or_default();
                    self.bus.check("evt.bridge.turn.v2", &part["body"])?;
                    found.push((at.into(), id.into(), part["body"].clone()));
                }
            }
        }
        if found.is_empty() {
            return refused(format!(
                "no worker or topic of {}#{} has the end of a turn that could write",
                ov.item.repo.as_deref().unwrap_or_default(),
                task["issue"]
            ));
        }
        // Stable: a round end that was paid follows the end that owed it.
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let mut ids = Vec::new();
        for (_, id, body) in found {
            let draft = Draft::new("evt.bridge.turn", body).v(2).id(&id);
            self.bus.hub.publish(draft).await?;
            ids.push(id);
        }
        done(Changed {
            before: Some(json!({"task":task})),
            after: Some(json!({"task":task,"published":ids})),
            ..Default::default()
        })
    }
}

/// A note's document before and after the write of `request`, which later
/// writes may have followed.
fn change(now: &Value, request: &str, at: Option<At>) -> (Value, Value) {
    let through = |value: &mut Value, field: &str, own: bool| {
        let rows = list(value, field);
        let Some(i) = rows.iter().position(|r| r["request"] == request) else {
            return;
        };
        let kept = rows[..i + usize::from(own)].to_vec();
        if kept.is_empty() {
            value.as_object_mut().unwrap().remove(field);
        } else {
            value[field] = json!(kept);
        }
    };
    let mut after = now.clone();
    let of = |field: &str, key: &str| {
        list(now, field)
            .iter()
            .find(|m| m["request"] == request)
            .map(|m| m[key].clone())
    };
    // The way of the row says which later writes there can be: none after a
    // drop, and after a deliver that is done the turn, which it started.
    if let Some(to) = of("moves", "to") {
        after["seat"] = to;
        after.as_object_mut().unwrap().remove("end");
        through(&mut after, "moves", true);
    }
    through(&mut after, "overrides", true);
    if matches!(at, Some(At::None)) {
        return (Value::Null, after);
    }
    let mut before = after.clone();
    before.as_object_mut().unwrap().remove("end");
    if let Some(from) = of("moves", "from") {
        before["seat"] = from;
    }
    through(&mut before, "moves", false);
    through(&mut before, "overrides", false);
    (before, after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_control_seat_takes_its_topics_notes_and_a_worker_its_own_alone() {
        let desk = json!({"kind":"control","name":"desk"});
        let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
        let other = json!({"kind":"topic","name":"desk","repo":"demo","issue":13});
        let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        for (name, takes, leaves) in [
            ("desk", vec![&desk, &topic, &other], vec![&worker]),
            (
                "topic.desk.demo.12",
                vec![&desk, &topic],
                vec![&other, &worker],
            ),
            ("worker.impl.demo.12", vec![&worker], vec![&desk, &topic]),
            ("deputy", vec![], vec![&desk, &topic, &worker]),
        ] {
            for seat in takes {
                assert!(ours(name, seat), "{name} {seat}");
            }
            for seat in leaves {
                assert!(!ours(name, seat), "{name} {seat}");
            }
        }
    }

    #[test]
    fn a_record_tells_its_own_write_from_those_before_and_after() {
        let seat = |name: &str| json!({"kind":"control","name":name});
        let row = |id: &str, way: &str| json!({"request":id,"way":way,"outcome":"done"});
        let now = json!({"note":"n","seat":seat("c"),
            "moves":[{"from":seat("a"),"to":seat("b"),"request":"r1"},
                {"from":seat("b"),"to":seat("c"),"request":"r2"}],
            "overrides":[row("r1", MOVE), row("r2", MOVE)],
            "end":{"kind":"turn","turn":"20261219T120000Z-x"}});
        let (before, after) = change(&now, "r1", Some(At::None));
        assert_eq!(before, Value::Null);
        assert_eq!(after["seat"], seat("b"));
        assert!(after.get("end").is_none());
        assert_eq!(list(&after, "moves").len(), 1);
        let (before, last) = change(&now, "r2", Some(At::Revision(4)));
        assert_eq!(before, after);
        assert_eq!(last["seat"], seat("c"));
        assert_eq!(list(&last, "overrides").len(), 2);
    }
}
