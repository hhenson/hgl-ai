//! The unit's ways out (design/v3/3-contracts.md, "The way out"): what
//! `req.bridge.override` does to one named note, tree or task. The kit claims
//! the request, records it and answers it. A way is asked again under its
//! request's id until it is done or refused, so each finds its own write.
//!
//! A note's way is a write of the note's document at the revision that the
//! operator read. `drop` and `move` need no more, so any bridge does them.
//! `deliver` leaves a row that the seat's own bridge acts on ([`passed`]).
//! `ready` leaves one in the document of the task's implementor.
use super::*;
use accounts::{Adaptor, Fault, Program, Said};
use bindings::list;
use kit::{
    About, HubError, Override, WayOutcome,
    hub::Seat,
    way::{Aside, At, Changed},
};
use sha2::{Digest, Sha256};

mod renew;
pub(super) use renew::every_part;

pub(super) const DELIVER: &str = "deliver";
pub(super) const READY: &str = "ready";
pub(super) const DROP: &str = "drop";
pub(super) const MOVE: &str = "move";
pub(super) const TREE_REMOVE: &str = "tree-remove";
pub(super) const TREE_SET_BRANCH: &str = "tree-set-branch";
pub(super) const TURNS: &str = "turns";
pub(super) const SEAT_RENEW: &str = "seat-renew";
/// What the turn of a `ready` makes.
pub(super) const MADE: &str = "evt.roles.ready";
const ASIDE: &str = "doc.bridge.aside.";
const MOVE_REPLY: &str = "doc.bridge.move-reply.";
/// A note's or a seat's document as it was before the write of an override, by its request.
const BEFORE: &str = "doc.bridge.before.";
pub(super) const WAYS: [&str; 8] = [
    DELIVER,
    READY,
    DROP,
    MOVE,
    TREE_REMOVE,
    TREE_SET_BRANCH,
    TURNS,
    SEAT_RENEW,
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
    /// The document without that wait, and the wait as it was proven. The work can be
    /// replaced from here on: [`replies::stands`] is asked right before the write.
    Ends(Value, replies::Match),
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
        let proven = match replies::prove(bus, value, ask, msg).await {
            Ok(None) => continue,
            Ok(Some(proven)) => proven,
            Err(error) if error.is::<replies::Pending>() => return Ok(Release::Later),
            Err(error) => {
                tracing::warn!("a moved reply to {name} is not proven: {error:#}");
                return Ok(Release::Later);
            }
        };
        let journal = dispatch::journal(bus, name, value).await?;
        if dispatch::publishing(&bus.senders, value, &journal, msg) {
            return Ok(Release::Later);
        }
        let mut next = value.clone();
        // The reply is there, so the ask of a turn that still runs is over too.
        dispatch::retire(&mut next, |a| a["id"] == ask["id"]);
        let found = replies::Match {
            ask: proven,
            source: name.into(),
        };
        return Ok(Release::Ends(next, found));
    }
    Ok(Release::Nothing)
}

/// The first `ready` in the document of an implementor that waits for its turn. One of
/// a life of the task that is over waits for none.
pub(super) fn readies(seat: &Value) -> Option<&Value> {
    list(seat, "overrides")
        .iter()
        .find(|r| pends(r) && r["life"] == bindings::life(seat))
}

fn pends(row: &Value) -> bool {
    row["way"] == READY && row.get("outcome").is_none()
}

/// Why a Ready does not go out.
#[derive(Debug)]
pub(super) struct Unfit(String);

impl std::fmt::Display for Unfit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Unfit {}

/// The one Ready that an override asks for, by its row in the implementor's document.
pub(super) struct Made {
    pub id: String,
    /// The implementor, by its parts.
    seat: Value,
    row: Value,
}

impl Made {
    fn of(seat: &Value, row: &Value) -> Result<Self> {
        let request = row["request"].as_str().context("no request")?;
        Ok(Self {
            // Another message can have it: who reads it looks at what it is.
            id: format!("ready-{:x}", Sha256::digest(request)),
            seat: seat["seat"].clone(),
            row: row.clone(),
        })
    }

    /// The Ready that the turn of the document `seat` sends has to be the one that its
    /// override asks for. Roles learns the pull request from its notes alone, so one that
    /// it does not name is named here. None: the turn has no override.
    pub fn fit(seat: &Value, about: &mut About, body: &Value) -> Result<Option<Self>> {
        let flow = seat["turn"].get("flow");
        if body.get("rule") != flow {
            let why = match flow {
                Some(rule) => format!("Copy this turn's flow into Ready.rule exactly: {rule}"),
                None => "Omit Ready.rule because this turn has no flow row".into(),
            };
            return Err(Unfit(why).into());
        }
        let by = seat["turn"].get("override");
        if body.get("override") != by {
            return Err(Unfit("its Ready names another override than its turn".into()).into());
        }
        let Some(request) = by.and_then(Value::as_str) else {
            return Ok(None);
        };
        let row = seat["turn"]
            .get("waived")
            .filter(|r| r["request"] == request)
            .or_else(|| row(seat, request))
            .context("the override has no row")?;
        let (head, pr) = (row["head"].as_str(), row["pr"].as_u64());
        about.pr = about.pr.or(pr);
        if about.head.as_deref() != head || about.pr != pr {
            let what = |head: Option<&str>, pr: Option<u64>| {
                let pr = pr.map_or("no pull request".into(), |pr| format!("pull request {pr}"));
                format!("{pr} at {}", head.unwrap_or("no head"))
            };
            return Err(Unfit(format!(
                "its Ready is of {}, and the override names {}",
                what(about.head.as_deref(), about.pr),
                what(head, pr)
            ))
            .into());
        }
        Self::of(seat, row).map(Some)
    }

    /// Whether `msg` is this Ready.
    fn is(&self, msg: &Message) -> bool {
        let about = msg.env.about.clone().unwrap_or_default();
        msg.env.kind == MADE
            && msg.body["override"] == self.row["request"]
            && msg.env.from_seat().map(|seat| json!(seat)).as_ref() == Some(&self.seat)
            && json!({"repo":about.repo,"issue":about.issue})
                == json!({"repo":self.seat["repo"],"issue":self.seat["issue"]})
            && about.head.as_deref() == self.row["head"].as_str()
            && about.pr == self.row["pr"].as_u64()
    }

    /// Whether it is on the hub. An error where another message has its id.
    pub async fn sent(&self, bus: &Bus) -> Result<bool> {
        match bus.hub.fetch(&self.id).await {
            Ok(None) => Ok(false),
            Ok(Some(msg)) if self.is(&msg) => Ok(true),
            // This bridge may read each Ready, so what it may not read is none.
            Ok(Some(_)) | Err(HubError::Denied { .. }) => {
                let why = format!("{} is another message's id: ask with a new --id", self.id);
                Err(Unfit(why).into())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// What the record of its override says. `turn`: the one that made it, where known.
    fn changed(&self, task: &str, ov: &Override, turn: &Value) -> Changed {
        let head = self.row["head"].as_str().unwrap_or_default();
        let mut after = json!({"ready":self.id});
        if turn.is_string() {
            after["turn"] = turn.clone();
        }
        Changed {
            set_aside: vec![format!("the release tests of {task} at {head}")],
            before: Some(json!(ov.item)),
            after: Some(after),
            ..Default::default()
        }
    }

    /// Another message under the same id is no evidence of publication.
    async fn is_out(&self, bus: &Bus) -> Result<bool> {
        match self.sent(bus).await {
            Err(error) if error.is::<Unfit>() => Ok(false),
            sent => sent,
        }
    }

    /// The pull request and its head are still what the operator read.
    pub async fn stands(&self, bus: &Bus) -> Result<()> {
        let repo = self.seat["repo"].as_str().context("no repository")?;
        let issue = self.seat["issue"].as_u64().context("no issue")?;
        let head = self.row["head"].as_str().context("no head")?;
        check_grant(bus, &self.row).await?;
        match other_pull(bus, (repo, issue), head, self.row["pr"].as_u64()).await? {
            Some(why) => Err(Unfit(why).into()),
            None => Ok(()),
        }
    }
}

pub(super) async fn check_grant(bus: &Bus, row: &Value) -> Result<()> {
    if let Some(id) = row["waiver"].as_str() {
        let rules = bus.hub.doc_get(RULES).await?.context("missing rules")?;
        let waiver = &rules.value["waivers"][id];
        if waiver != &row["grant"] || !live(waiver, bus.hub.clock().now()) {
            return Err(Unfit("the waiver is no longer in force".into()).into());
        }
    }
    Ok(())
}

async fn open_pulls(bus: &Bus, repo: &str, issue: u64) -> Result<Vec<(u64, String)>> {
    let token = kit::hub::key_token(repo).map_err(anyhow::Error::msg)?;
    let mut open = Vec::new();
    for name in bus.hub.doc_keys(&format!("doc.state.pr.{token}.")).await? {
        let Some(doc) = bus.hub.doc_get(&name).await? else {
            continue;
        };
        let pr = doc.value;
        let of = pr["task"]["repo"] == repo && pr["task"]["issue"] == issue;
        if of && pr["closed"] != true && pr.get("landed").is_none() {
            let at = pr["head"].as_str().unwrap_or_default().to_owned();
            open.push((pr["number"].as_u64().context("no number")?, at));
        }
    }
    Ok(open)
}

/// Why the pull request and the head that an operator read are not the task's now.
async fn other_pull(
    bus: &Bus,
    (repo, issue): (&str, u64),
    head: &str,
    named: Option<u64>,
) -> Result<Option<String>> {
    let task = format!("{repo}#{issue}");
    let open = open_pulls(bus, repo, issue).await?;
    Ok(match (named, open.first()) {
        (None, None) => None,
        (None, Some((n, at))) => Some(format!(
            "{task} has pull request {n}, at {at}: read it, then name it with --pr {n}"
        )),
        (Some(named), _) => match open.iter().find(|(n, _)| *n == named) {
            None => Some(format!("{named} is no open pull request of {task}")),
            Some((_, at)) if at.as_str() == head => None,
            Some((_, at)) => Some(format!(
                "pull request {named} is at {at}, and not at {head}: look again"
            )),
        },
    })
}

fn live(grant: &Value, now: Time) -> bool {
    grant["until"]
        .as_str()
        .and_then(kit::clock::parse_stamp)
        .is_some_and(|end| now < end)
}

/// A waiver can release only the one outstanding Ready build. The task's
/// other waits, a manual override and a round end retain their priority.
fn waived(seat: &Value, grants: &Value, now: Time) -> Option<Value> {
    let grants = grants.as_object()?;
    let worker = &seat["seat"];
    if worker["kind"] != "worker"
        || worker["role"] != "impl"
        || over(seat)
        || readies(seat).is_some()
        || seat.get("turn").is_some()
        || bindings::owing(seat, bindings::host(seat)?)
            .next()
            .is_some()
    {
        return None;
    }
    let mut waits = list(seat, "asks").iter().filter(|a| dispatch::waiting(a));
    let ask = waits.next()?;
    let repo = worker["repo"].as_str()?;
    let issue = worker["issue"].as_u64()?;
    let head = ask["head"].as_str()?;
    if waits.next().is_some()
        || ask["kind"] != "build"
        || ask["purpose"] != "ready"
        || ask.get("request").is_some()
        || !kit::hub::is_head(head)
        || ask["task"]["repo"] != repo
        || ask["task"]["issue"] != issue
    {
        return None;
    }
    let ask_id = ask["id"].as_str()?;
    let life = bindings::life(seat);
    grants.iter().find_map(|(id, grant)| {
        let set = &grant["set"];
        if grant["proof"] != "tested-alone"
            || grant["repo"] != repo
            || grant["issue"] != issue
            || grant["head"] != head
            || !live(grant, now)
            || set["by"].as_str()?.is_empty()
            || set["reason"].as_str()?.is_empty()
        {
            return None;
        }
        let revision = set["rev"].as_u64()?;
        let key = json!([repo, issue, life, ask_id, id, revision]);
        let request = format!("waiver-{:x}", Sha256::digest(key.to_string()));
        row(seat, &request).is_none().then(|| {
            json!({
                "request":request,"way":READY,"head":head,"life":life,
                "ask":ask_id,"waiver":id,"grant":grant
            })
        })
    })
}

pub(super) async fn waiver(bus: &Bus, seat: &Value, grants: &Value) -> Result<Option<Value>> {
    let Some(mut row) = waived(seat, grants, bus.hub.clock().now()) else {
        return Ok(None);
    };
    let repo = seat["seat"]["repo"].as_str().context("no repository")?;
    let issue = seat["seat"]["issue"].as_u64().context("no issue")?;
    match open_pulls(bus, repo, issue).await?.as_slice() {
        [] => {}
        [(pr, head)] if row["head"] == head.as_str() => row["pr"] = json!(pr),
        _ => return Ok(None),
    }
    Ok(Some(row))
}

/// Recheck the wait under the seat lock. The rules revision is fenced
/// separately by work::begin.
pub(super) fn still_waived(seat: &Value, row: &Value, now: Time) -> bool {
    let Some(id) = row["waiver"].as_str() else {
        return false;
    };
    let grants = json!({(id):row["grant"]});
    waived(seat, &grants, now).is_some_and(|r| r["request"] == row["request"])
}

pub(super) fn expired(turn: &Value, now: Time) -> bool {
    turn.get("waived")
        .is_some_and(|row| !live(&row["grant"], now))
}

fn reported(out: &TurnOut) -> bool {
    out.ending.is_none()
        && list(&out.result, "messages")
            .iter()
            .any(|m| m["kind"] == MADE)
}

/// An interrupted turn can have published before its result was saved.
/// Close any in-flight reservation before treating an absent event as final.
pub(super) async fn recover_waiver(bus: &Bus, seat: &Value, out: &TurnOut) -> Result<bool> {
    let turn = &seat["turn"];
    let Some(row) = turn.get("waived").filter(|_| !reported(out)) else {
        return Ok(false);
    };
    bound::close_ready_slot(bus, turn).await?;
    Made::of(seat, row)?.is_out(bus).await
}

/// Decide the `ready` that started `turn`, in the write that ends it.
pub(super) fn decide_ready(
    seat: &mut Value,
    turn: &Value,
    out: &TurnOut,
    recovered: bool,
) -> Result<()> {
    let Some(request) = turn.get("override") else {
        return Ok(());
    };
    let made = recovered || reported(out);
    if let Some(waived) = turn.get("waived") {
        // Keep the wait until success so a refusal cannot lose its real reply.
        push(seat, "overrides", waived.clone())?;
        if made {
            dispatch::retire(seat, |ask| ask["id"] == waived["ask"]);
        }
    }
    let rows = seat.get_mut("overrides").and_then(Value::as_array_mut);
    let own = |r: &&mut Value| r["request"] == *request;
    let Some(row) = rows.into_iter().flatten().find(own) else {
        return Ok(());
    };
    row["turn"] = turn["id"].clone();
    row["outcome"] = json!(if made { "done" } else { "refused" });
    if !made {
        let ending = out.ending.as_ref();
        let said = [
            out.diagnostics.get("error"),
            ending.and_then(|e| e.get("why")),
            ending.and_then(|e| e.get("kind")),
        ];
        let why = said.into_iter().flatten().find_map(Value::as_str);
        row["why"] = json!(why.unwrap_or(out.outcome.as_str()));
    }
    Ok(())
}

/// Refuse each `ready` that waits in the document `seat`. False: none does.
pub(super) fn refuse_ready(seat: &mut Value, why: &str) -> bool {
    let rows = seat.get_mut("overrides").and_then(Value::as_array_mut);
    let mut any = false;
    for row in rows.into_iter().flatten().filter(|row| pends(row)) {
        row["outcome"] = json!("refused");
        row["why"] = json!(why);
        any = true;
    }
    any
}

pub(super) const STOPPED: &str = "the implementor's bridge answered stopped for a restart \
    of its host, and starts no turn in this boot: restart it, then ask anew";
pub(super) const OVER: &str = "the task is over: its implementor makes no Ready";
pub(super) const OWES: &str = "the implementor owes a round end, so the forge lacks its \
    work: ask again once it is done";

/// The command that ends a wait for a build or a test run. `task` is named for a
/// control seat, whose waits are of several.
pub(super) fn end_wait(seat: &str, ask: &Value, task: &Value) -> String {
    let of = match (task["repo"].as_str(), task["issue"].as_u64()) {
        (Some(repo), Some(issue)) if !seat::is_bound(seat) => format!(" --task {repo}#{issue}"),
        _ => String::new(),
    };
    let ask = ask.as_str().unwrap_or("ASK");
    format!("`hgl-ai bridge end wait {seat} {ask}{of} --reason REASON`")
}

/// The command that ends a turn.
pub(super) fn end_turn(turn: &str) -> String {
    format!("`hgl-ai bridge end turn {turn} --reason REASON`")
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

/// Why a closure whose close has begun is not dropped: the seat's waits are over by
/// it, and its topic may be. That holds while no bridge serves the seat too, as the
/// next one goes on with the close.
fn closes(found: &Found) -> Option<String> {
    let doc = found.read()?;
    if !topics::close_begun(&doc.value) || doc.value.get("end").is_some() {
        return None;
    }
    let (id, at) = (&found.id, doc.revision.0);
    Some(format!(
        "the close of its task has begun with {id}, so it is not dropped any more. The \
         bridge that serves its seat, now or next, ends it: \
         `hgl-ai bridge override deliver {id} --at {at}` takes it past a hold or a login"
    ))
}

pub(super) fn played(tree: PlayedTree) -> Arc<dyn Adaptor> {
    Arc::new(ScriptedTree(tree))
}

/// `hgl-ai tree`, or what a test plays for it.
pub(super) fn tree(opts: &Options) -> Arc<dyn Adaptor> {
    match &opts.played_tree {
        Some(tree) => played(tree.clone()),
        None => Arc::new(Program::tree(opts)),
    }
}

/// Send a Tree request and validate the command's envelope. Each caller
/// decides which diagnostics it can expose and checks the returned identity.
pub(super) async fn tree_request(
    bus: &Bus,
    tree: &dyn Adaptor,
    command: &str,
    request: &Value,
    failure: impl FnOnce(Fault) -> anyhow::Error,
) -> Result<Said> {
    let file = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(file.as_file(), request)?;
    let path = file.path().to_str().context("no path for the request")?;
    let said = tree
        .ask(&[command, "--request", path, "--json"])
        .await
        .map_err(failure)?;
    let record = json!({"args":["--request","request.json","--json"],"request":request,
        "exit":said.exit,"result":said.result});
    bus.check(&format!("cmd.tree.{command}.v1"), &record)
        .with_context(|| format!("tree {command} gave an invalid answer"))?;
    Ok(said)
}

pub(super) struct Ways {
    bus: Bus,
    /// Has the locks of the seats.
    data: std::path::PathBuf,
    tree: Arc<dyn Adaptor>,
    shown: tuning::Shown,
    /// What the seat loop last said of the turns that run.
    waiting: passed::Waiting,
}

impl Ways {
    pub fn new(
        bus: &Bus,
        opts: &Options,
        shown: &tuning::Shown,
        waiting: &passed::Waiting,
    ) -> Self {
        Self {
            bus: bus.clone(),
            data: opts.data_dir.clone(),
            tree: tree(opts),
            shown: shown.clone(),
            waiting: waiting.clone(),
        }
    }

    /// None: not yet, or its outcome is not known. It is asked again.
    pub async fn go(&self, req: &Message, ov: &Override) -> Option<WayOutcome> {
        // The contract of the request's version says what each way names.
        let contract = format!("override.bridge.v{}", req.env.v);
        if self.bus.check(&contract, &req.body).is_err() {
            return Some(WayOutcome::Refused(format!(
                "not a {} of {contract}: `hgl-ai bridge override` states it",
                ov.way
            )));
        }
        let went = match ov.way.as_str() {
            DELIVER | DROP | MOVE => self.note(req, ov).await,
            TREE_REMOVE | TREE_SET_BRANCH => self.tree(req, ov).await,
            TURNS => self.turns(ov).await,
            SEAT_RENEW => Box::pin(self.renew(req, ov)).await,
            _ => self.ready(req, ov).await,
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
            let mut found = self.find(id).await?;
            if let Some(doc) = found.read()
                && row(&doc.value, request).is_some()
            {
                if ov.way == MOVE
                    && found.msg.is_none()
                    && list(&doc.value, "moves")
                        .iter()
                        .any(|m| m["request"] == request && m["reply"] == true)
                {
                    let key = format!("{MOVE_REPLY}{request}");
                    let kept = self
                        .bus
                        .hub
                        .doc_get(&key)
                        .await?
                        .context("missing moved reply")?;
                    let aside: Aside = serde_json::from_value(kept.value)?;
                    let msg = aside.message().map_err(anyhow::Error::msg)?;
                    ensure!(
                        msg.env.id == id && msg.env.about.as_ref().is_some_and(|a| a.ask.is_some()),
                        "wrong moved reply"
                    );
                    found.msg = Some(msg);
                }
                return self.written(req, ov, &found).await;
            }
            if ov.way == DROP
                && let Some(why) = closes(&found)
            {
                return refused(why);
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
            if let Some(doc) = &found.doc {
                // Every try has the revision that the operator read, so one value.
                self.keep(&format!("{BEFORE}{request}"), doc.value.clone())
                    .await?;
            }
            match self.bus.put(&found.key, next, found.at()).await {
                // Read again: the revision that the operator named is gone.
                Err(HubError::Conflict { .. }) | Ok(_) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Write a document once. One that is there is of a try before this.
    async fn keep(&self, name: &str, value: Value) -> Result<bool> {
        match self.bus.hub.doc_create(name, value).await {
            Ok(_) => Ok(true),
            Err(HubError::Conflict { .. }) => Ok(false),
            Err(e) => Err(e.into()),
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
        let decided = found.read().map(|d| &d.value);
        if decided.is_some_and(|value| value.get(passed::GIVEN_UP).is_some()) {
            return Some(format!(
                "{id} waits no longer: its seat gave it up, and no seat takes it"
            ));
        }
        let end = decided.and_then(|value| value.get("end"));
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
        let Some(msg) = &found.msg else {
            return Ok(Err(format!(
                "the hub holds {id} no longer, so no turn can have it: \
                 `hgl-ai bridge override drop {id}` gives it up"
            )));
        };
        let seat = found.seat()?;
        let to: Seat = serde_json::from_value(seat.clone())?;
        if msg.env.kind == deputy::WAKE {
            let rules = self.bus.hub.doc_get(RULES).await?.context("no rules")?;
            if !deputy::woken(&rules.value, msg, &to) {
                return Ok(Err(format!(
                    "{id} is a wake, which only the deputy takes, from the notifier: \
                     `hgl-ai bridge override drop {id}` gives it up"
                )));
            }
        }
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
            self.keep(&name, serde_json::to_value(aside)?).await?;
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
        if msg.env.kind == deputy::WAKE {
            return Ok(Err(format!(
                "{id} wakes the deputy, and no other seat takes it: \
                 `hgl-ai bridge override drop {id}` gives it up"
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
        // Before the move, which would stand with no seat told of it.
        if let Some(sent) = self.bus.hub.fetch(request).await?
            && !tells(&sent, id, &to)
        {
            return Ok(Err(format!(
                "the request's id {request} is another message's: ask with a new --id"
            )));
        }
        // Preserve a reply before committing the move. A live source can
        // lose its lease before it clears the wait, even before the mark.
        let reply = msg.env.about.as_ref().is_some_and(|a| a.ask.is_some());
        if reply {
            let kept = Aside {
                message: msg.to_json(),
                place: msg.place.clone(),
                accepted_at: msg.accepted_at(),
                skip: None,
                unskip: None,
                extra: Default::default(),
            };
            self.keep(
                &format!("{MOVE_REPLY}{request}"),
                serde_json::to_value(kept)?,
            )
            .await?;
        }
        let mut next = found.value()?;
        settle(&mut next, "refused");
        next["seat"] = json!(to);
        let at = utc_stamp(self.bus.hub.clock().now());
        push(
            &mut next,
            "moves",
            json!({"from":from,"to":to,"request":request,"at":at,"reply":reply}),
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
        let after = after(&doc.value, request);
        let before = match ov.item.at {
            Some(At::None) => Value::Null,
            _ => {
                let kept = self.bus.hub.doc_get(&format!("{BEFORE}{request}")).await?;
                // A bridge from before this kept none. Then the item names its revision.
                kept.map_or_else(|| json!(ov.item), |kept| kept.value)
            }
        };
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
                        None if doc.value.get(passed::GIVEN_UP).is_some() => {
                            format!("{} was given up by its seat before its turn", found.id)
                        }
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
                // The aside predates the decision and preserves the exact
                // event facts even when NOTE expires before the kit receipt.
                let kept;
                let msg = if let Some(msg) = &found.msg {
                    Some(msg)
                } else if doc.value["end"]["aside"] == found.id {
                    let name = format!("{ASIDE}{}", found.id);
                    let aside = self
                        .bus
                        .hub
                        .doc_get(&name)
                        .await?
                        .context("missing aside")?;
                    let aside: Aside = serde_json::from_value(aside.value)?;
                    kept = aside.message().map_err(anyhow::Error::msg)?;
                    ensure!(kept.env.id == found.id, "wrong aside");
                    Some(&kept)
                } else {
                    None
                };
                completion::given_up(&self.bus, (&found.id, msg), seat, request, &ov.reason)
                    .await?;
                changed.aside = doc.value["end"]["aside"].as_str().map(str::to_owned);
                done(changed)
            }
            _ => {
                let row = list(&doc.value, "moves")
                    .iter()
                    .find(|m| m["request"] == request)
                    .context("no move")?;
                if let Some(msg) = &found.msg {
                    completion::moved(&self.bus, request, msg, &row["from"], &row["to"]).await?;
                    self.tell(request, msg, &row["to"]).await?;
                } else {
                    // The destination can already have ended the note. Verify
                    // both publications without repeating either side effect.
                    let to: Seat = serde_json::from_value(row["to"].clone())?;
                    let sent = self
                        .bus
                        .hub
                        .fetch(request)
                        .await?
                        .context("missing forwarding note")?;
                    ensure!(tells(&sent, &found.id, &to), "wrong forwarding note");
                    let id = completion::move_id(request);
                    let event = self.bus.hub.fetch(&id).await?.context("missing move")?;
                    ensure!(
                        event.env.kind == "evt.bridge.note"
                            && event.env.v == 1
                            && event.body["state"] == "ended"
                            && event.body["end"] == "move"
                            && event.body["note"] == found.id
                            && event.body["seat"] == row["from"]
                            && event.body["moved_to"] == row["to"]
                            && event.body["task"] == dispatch::task(&sent),
                        "wrong move"
                    );
                }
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
        let to: Seat = serde_json::from_value(to.clone())?;
        if let Some(sent) = self.bus.hub.fetch(request).await? {
            ensure!(
                tells(&sent, &msg.env.id, &to),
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
        let mark = format!("doc.bridge.move-way.{request}");
        let Some(msg) = &found.msg else {
            // A legacy move with neither proof nor an explicit no-ask
            // decision cannot establish that a release finished.
            if row["reply"] == false {
                return Ok(Some(None));
            }
            return Ok(self.released_wait(&mark).await?.filter(Option::is_some));
        };
        if msg.env.about.as_ref().is_none_or(|a| a.ask.is_none()) {
            return Ok(Some(None));
        }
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
        self.released_wait(&mark).await
    }

    async fn released_wait(&self, mark: &str) -> Result<Option<Option<String>>> {
        let Some(mark) = self.bus.hub.doc_get(mark).await? else {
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
        let marked = |ask: &Value| self.keep(mark, json!({"ask":ask,"seat":name}));
        if seat::is_bound(name) {
            // Any bridge may write these, at the revision that it read.
            let record = self.bus.bound.open(name);
            let mut record = record.lock().await;
            loop {
                seat::read(&self.bus, &mut record).await?;
                match release(&self.bus, &key, &record.value, msg).await? {
                    Release::Nothing => return Ok(true),
                    Release::Later => return Ok(false),
                    Release::Ends(next, found) => {
                        marked(&found.ask["id"]).await?;
                        let of = (key.as_str(), &record.value);
                        if !replies::stands(&self.bus, of, None, msg, &found).await? {
                            return Ok(false);
                        }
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
        seat::check(&self.bus, name, Some(doc.revision), &doc.value)?;
        let (next, found) = match release(&self.bus, &key, &doc.value, msg).await? {
            Release::Nothing => return Ok(true),
            Release::Later => return Ok(false),
            Release::Ends(next, found) => (next, found),
        };
        marked(&found.ask["id"]).await?;
        // The bridge that holds the lease is the one writer. It ends the wait as
        // it finds the note moved ([`SeatRt::released`]).
        let now = self.bus.hub.clock().now();
        let lease = self.shown.tuning().seat_lease();
        if doc.value.get("serving").is_some() && now - doc.created < lease {
            return Ok(false);
        }
        self.bus.check("doc.bridge.seat.v3", &next)?;
        if !replies::stands(&self.bus, (&key, &doc.value), None, msg, &found).await? {
            return Ok(false);
        }
        self.bus.hub.doc_update(&key, next, doc.revision).await?;
        Ok(true)
    }

    /// Publish Ready though no release test passed. The bridge of the implementor's
    /// binding in force starts the turn by the row that this leaves, under a hold or a
    /// spent login too, and the turn's end decides it.
    async fn ready(&self, req: &Message, ov: &Override) -> Result<Option<WayOutcome>> {
        let request = req.env.id.as_str();
        let repo = ov.item.repo.clone().context("no repository")?;
        let issue = ov.item.extra["issue"].as_u64().context("no issue")?;
        let head = ov.item.head.as_deref().context("no head")?;
        let task = format!("{repo}#{issue}");
        let role = "impl".into();
        let of = repo.clone();
        let worker = Seat::Worker { role, repo, issue };
        let name = seat::key(&worker)?;
        let doc = self.bus.bound.open(&name);
        // Of a worker bound here only the bridge that has its lock writes: where that is
        // another one, the request is asked again, until it or a free lock takes it.
        let mut lock = None;
        let hold = || -> Result<_> {
            let locks = &self.bus.bound.locks;
            Ok(locks.share(&self.data, &seat::lock(&worker)?)?)
        };
        let mut read = false;
        loop {
            let mut record = doc.lock().await;
            // No row of a document that cannot be read counts, and none is written there
            // (hgl-ai#4393).
            let live = self.live(&mut record, lock.is_some()).await;
            let (value, writes) = match live {
                Ok(live) => live,
                Err(error) => {
                    let unread = error.downcast::<seat::Unread>()?;
                    // The Ready can be out all the same, and the answer is for good. What it
                    // has to be is the request's to say.
                    let asked = json!({"request":request,"head":head,"pr":ov.item.pr});
                    let made = Made::of(&json!({ "seat": worker }), &asked)?;
                    if made.is_out(&self.bus).await? {
                        return done(made.changed(&task, ov, &Value::Null));
                    }
                    return refused(format!(
                        "{unread}: the check `seat-documents` names the way past it. No Ready of \
                         this request is out"
                    ));
                }
            };
            if let Some(own) = row(&value, request) {
                if !(pends(own) && over(&value)) {
                    return self.made(&value, own, &task, ov).await;
                }
                if !writes {
                    lock = hold()?;
                    if lock.is_none() {
                        return Ok(None);
                    }
                    continue;
                }
                // Decided for good: the task can be opened again.
                let mut next = value.clone();
                refuse_ready(&mut next, OVER);
                record.save_if_current(&self.bus, next).await?;
                continue;
            }
            if !read {
                // Not under the record, which the seat's own loop writes too.
                drop(record);
                if let Some(why) = other_pull(&self.bus, (&of, issue), head, ov.item.pr).await? {
                    return refused(why);
                }
                read = true;
                continue;
            }
            if let Some(why) = not_ready(&value, &name, &task) {
                return refused(why);
            }
            if !writes {
                // Read again with the lock: what the look before it saw can be old.
                lock = hold()?;
                if lock.is_none() {
                    return Ok(None);
                }
                continue;
            }
            let mut next = value.clone();
            let mut asked = json!({"request":request,"way":READY,"head":head,
                "life":bindings::life(&value)});
            if let Some(pr) = ov.item.pr {
                asked["pr"] = json!(pr);
            }
            push(&mut next, "overrides", asked)?;
            record.save_if_current(&self.bus, next).await?;
        }
    }

    /// The worker's document as it is, and whether it may be written. Of a worker bound here
    /// it is only looked at until the worker's lock is `held`: a write of `record` whose
    /// outcome is not known is settled under the lock alone.
    async fn live(&self, record: &mut Record, held: bool) -> Result<(Value, bool)> {
        let here =
            |value: &Value| Ok::<_, anyhow::Error>(bindings::host(value) == Some(self.bus.host()?));
        if !held
            && let Some(live) = record.observe(&self.bus).await?
            && here(&live.value)?
        {
            let name = seat::name_of(&record.name);
            seat::check(&self.bus, name, Some(live.revision), &live.value)?;
            return Ok((live.value, false));
        }
        seat::read(&self.bus, record).await?;
        let writes = held || !here(&record.value)?;
        Ok((record.value.clone(), writes))
    }

    /// What became of the `ready` whose row is `own` in the document `seat`.
    async fn made(
        &self,
        seat: &Value,
        own: &Value,
        task: &str,
        ov: &Override,
    ) -> Result<Option<WayOutcome>> {
        let made = Made::of(seat, own)?;
        let decided = own.get("outcome").is_some();
        // A turn that was cut short after it sent the Ready ended as failed.
        if own["outcome"] == "done" || (decided && made.is_out(&self.bus).await?) {
            return done(made.changed(task, ov, &own["turn"]));
        }
        if decided {
            let why = own["why"].as_str().unwrap_or("it gave no reason");
            return refused(match own["turn"].as_str() {
                Some(turn) => format!("turn {turn} made no Ready: {why}"),
                None => why.to_owned(),
            });
        }
        if own["life"] != bindings::life(seat) {
            return refused(OVER);
        }
        Ok(None)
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
        // cmd.tree.set-branch.v1 takes a task's tree, or one of v2.
        if ov.way == TREE_SET_BRANCH && key.contains('=') && key.split('=').count() != 3 {
            return refused(format!(
                "{key} has no branch to set: a main tree stands at `main`, and a test, debug \
                 or gate tree at a commit. Name the task's tree, HOST=REPO=ISSUE"
            ));
        }
        if let Some(turn) = self.runs_in(key).await? {
            return refused(format!(
                "turn {turn} runs in {key}: ask again after its end, or end it: {}",
                end_turn(&turn)
            ));
        }
        // What a try cut short did is not known: then a tree that is gone was
        // removed by it.
        let mark = format!("doc.bridge.tree-way.{}", req.env.id);
        let again = !self.keep(&mark, json!({"way":ov.way,"tree":key})).await?;
        let words = match ov.way.as_str() {
            TREE_REMOVE => match legacy(key) {
                // It saves the work in every case, and takes no `--salvage`.
                Some([seat, repo, issue, ""]) => vec!["remove", seat, repo, issue, "--json"],
                Some([seat, repo, issue, review]) => {
                    vec!["remove", seat, repo, issue, review, "--json"]
                }
                None => vec!["remove", key, "--salvage", "--json"],
            },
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

    /// Publish the task's writing ends again, each as it is in its document. A row
    /// that is not an end of its seat and task is left out, and the record says so.
    async fn turns(&self, ov: &Override) -> Result<Option<WayOutcome>> {
        let task = json!({"repo":ov.item.repo,"issue":ov.item.extra["issue"]});
        let mut found: Vec<(String, String, Value, Option<About>)> = Vec::new();
        let mut left_out = Vec::new();
        for name in self.bus.hub.doc_keys(seat::SEATS).await? {
            let Some(seat) = seat::parts(seat::name_of(&name))
                .ok()
                .filter(|seat| seat::task(seat) == task)
            else {
                continue;
            };
            let Some(doc) = self.bus.hub.doc_get(&name).await? else {
                continue;
            };
            if doc.value["seat"] != json!(seat)
                || self.bus.check("doc.bridge.seat.v3", &doc.value).is_err()
            {
                left_out.push(name);
                continue;
            }
            for turn in list(&doc.value, "turns") {
                if turn["body"]["can_write"] != true {
                    continue;
                }
                let at = turn["body"]["started_at"].as_str().unwrap_or_default();
                for (part, done) in [(Some(turn), false), (turn["owed"].get("done"), true)] {
                    let Some(part) = part else { continue };
                    let id = part["id"].as_str().context("no end id")?;
                    if is_end(&seat, turn, &part["body"], done)
                        && let Ok(about) = completion::stored_about(part)
                    {
                        found.push((at.into(), id.into(), part["body"].clone(), about));
                    } else {
                        left_out.push(format!("{id} of {name}"));
                    }
                }
            }
        }
        if !left_out.is_empty() {
            tracing::warn!(
                "no ends of {task}, so not published: {}",
                left_out.join(", ")
            );
        }
        if found.is_empty() {
            let mut why = format!(
                "no worker or topic of {}#{} has the end of a turn that could write",
                ov.item.repo.as_deref().unwrap_or_default(),
                task["issue"]
            );
            if !left_out.is_empty() {
                why += &format!("; not of that seat and task: {}", left_out.join(", "));
            }
            return refused(why);
        }
        // Stable: a round end that was paid follows the end that owed it.
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let mut ids = Vec::new();
        for (_, id, body, about) in found {
            let mut draft = Draft::new("evt.bridge.turn", body).v(3).id(&id);
            if let Some(about) = about {
                draft = draft.about(about);
            }
            self.bus.hub.publish(draft).await?;
            ids.push(id);
        }
        let mut after = json!({"task":task,"published":ids});
        if !left_out.is_empty() {
            after["left_out"] = json!(left_out);
        }
        done(Changed {
            before: Some(json!({"task":task})),
            after: Some(after),
            ..Default::default()
        })
    }
}

/// No turn of the seat starts for its task again.
pub(super) fn over(seat: &Value) -> bool {
    seat["cleared"] == true || seat.get("ended").is_some() || seat.get("closing").is_some()
}

/// Why no turn of the implementor `name` can make Ready of `task` now.
fn not_ready(seat: &Value, name: &str, task: &str) -> Option<String> {
    if over(seat) {
        return Some(format!("{task} is over: its implementor starts no turn"));
    }
    let Some(host) = bindings::host(seat) else {
        return Some(format!(
            "{task} has no implementor with a binding in force, so no bridge starts its \
             turn: the coordinator binds it"
        ));
    };
    if let Some(other) = readies(seat) {
        let other = other["request"].as_str().unwrap_or_default();
        return Some(format!("override {other} asks for it already"));
    }
    if let Some(ask) = list(seat, "asks").iter().find(|a| dispatch::waiting(a)) {
        return Some(format!(
            "{name} waits for its {} {}: ask again after it, or end the wait: {}",
            ask["kind"].as_str().unwrap_or_default(),
            ask["id"].as_str().unwrap_or_default(),
            end_wait(name, &ask["id"], &Value::Null)
        ));
    }
    let owes = bindings::owing(seat, host).next().is_some();
    owes.then(|| {
        format!(
            "{name} owes a round end on {host}, so the forge lacks its work: \
             ask again once it is done"
        )
    })
}

/// Whether `sent` is the notice that the note `id` was moved to `to`.
fn tells(sent: &Message, id: &str, to: &Seat) -> bool {
    let of = sent.env.about.as_ref().and_then(|a| a.note.as_deref());
    sent.env.kind == MOVED && of == Some(id) && sent.env.recipient().as_ref() == Some(to)
}

/// The words of tree's command for a tree that v2 made, by its key
/// `<host>.<seat>.<repo>-<issue>[-review]`: the seat, the repository, the issue and
/// `--review` or nothing. A host and a seat hold no dot. None: it is no such key.
fn legacy(key: &str) -> Option<[&str; 4]> {
    if key.contains('=') {
        return None;
    }
    let (_, rest) = key.split_once('.')?;
    let (seat, task) = rest.split_once('.')?;
    let (task, review) = match task.strip_suffix("-review") {
        Some(task) => (task, "--review"),
        None => (task, ""),
    };
    let (repo, issue) = task.rsplit_once('-')?;
    Some([seat, repo, issue, review])
}

/// Whether `body` is the end of a turn of `seat`, or, where `done`, says that the
/// round end which the end `turn` owed is done.
fn is_end(seat: &Seat, turn: &Value, body: &Value, done: bool) -> bool {
    let phase = match body["phase"].as_str() {
        Some("ended" | "failed") => !done,
        Some("round-end-done") => {
            done && body["from_turn"] == turn["id"] && body["id"] == turn["body"]["id"]
        }
        _ => false,
    };
    phase && body["seat"] == json!(seat) && body["task"] == seat::task(seat)
}

/// A note's document after the write of `request`, without the later writes that
/// may have followed.
fn after(now: &Value, request: &str) -> Value {
    let of = |row: &Value| row["request"] == request;
    let through = |value: &mut Value, field: &str| {
        if let Some(i) = list(value, field).iter().position(of) {
            value[field] = json!(list(value, field)[..=i]);
        }
    };
    let mut after = now.clone();
    // The way of the row says which later writes there can be: none after a
    // drop, and after a deliver that is done the turn, which it started.
    if let Some(row) = list(now, "moves").iter().find(|row| of(row)) {
        after["seat"] = row["to"].clone();
        after.as_object_mut().unwrap().remove("end");
        through(&mut after, "moves");
    }
    through(&mut after, "overrides");
    after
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
    fn a_record_tells_its_own_write_from_those_after() {
        let seat = |name: &str| json!({"kind":"control","name":name});
        let row = |id: &str, way: &str| json!({"request":id,"way":way,"outcome":"done"});
        let now = json!({"note":"n","seat":seat("c"),
            "moves":[{"from":seat("a"),"to":seat("b"),"request":"r1"},
                {"from":seat("b"),"to":seat("c"),"request":"r2"}],
            "overrides":[row("r1", MOVE), row("r2", MOVE)],
            "end":{"kind":"turn","turn":"20261219T120000Z-x"}});
        let first = after(&now, "r1");
        assert_eq!(first["seat"], seat("b"));
        assert!(first.get("end").is_none());
        assert_eq!(list(&first, "moves").len(), 1);
        assert_eq!(list(&first, "overrides").len(), 1);
        let last = after(&now, "r2");
        assert_eq!(last["seat"], seat("c"));
        assert_eq!(list(&last, "overrides").len(), 2);
    }

    const NAME: &str = "worker.impl.demo.12";
    const TOPIC: &str = "topic.desk.demo.12";

    fn build_of(n: usize) -> String {
        format!("20261217-000000-00000{n}")
    }

    fn record_of(n: usize) -> String {
        format!("doc.builder.build.{}", build_of(n))
    }

    /// A seat that waits for builds, the reply to each, and a bridge to move each.
    struct Moves {
        name: &'static str,
        hub: kit::hub::memory::MemoryHub,
        bridge: kit::hub::memory::MemoryClient,
        builder: kit::hub::memory::MemoryClient,
        replies: Vec<Message>,
        ways: Vec<Arc<Ways>>,
    }

    impl Moves {
        async fn new(count: usize) -> Self {
            Self::of(NAME, count, 0).await
        }

        /// The seat `name` waits for `count` builds, and its control seat for `older` more.
        async fn of(name: &'static str, count: usize, older: usize) -> Self {
            let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
            let contracts = Arc::new(Mutex::new(p.contracts));
            let connect = |unit: &str| p.hub.connect(unit);
            let (bridge, builder) = (connect("bridge.first"), connect("builder.build-a"));
            let own = json!(seat::parts(name).unwrap());
            let desk = json!({"kind":"control","name":"desk"});
            let (mut asks, mut ids, mut replies) = (Vec::new(), Vec::new(), Vec::new());
            for n in 0..count + older {
                let to = if n < count { &own } else { &desk };
                let seat: Seat = serde_json::from_value(to.clone()).unwrap();
                let (ask, id) = (format!("ask-{n}"), build_of(n));
                let head = "1111111111111111111111111111111111111111";
                let summary = json!({"v":1,"id":id,"repo":"demo","head":head,"host":"build-a",
                "platform":"linux","arch":"x86_64","executor":"local","status":"pass",
                "steps":[{"name":"compile","status":"pass"}],
                "started_at":"20261217T000000Z","log_dir":""});
                let mut record = summary.clone();
                for (field, value) in [
                    ("purpose", json!("iterate")),
                    ("unit", json!("demo")),
                    ("notify_parts", to.clone()),
                    (
                        "asked",
                        json!({"request":{
                    "env":{"id":ask,"kind":"req.builder.run","v":2,"time":"20261217T000000Z",
                        "sender":"bridge.first","about":{"repo":"demo","issue":12},
                        "role":"implementor","seat_parts":to,
                        "reply":"_INBOX.bridge.first.ask","until":"20261217T000500Z"},
                    "body":{"id":id,"repo":"demo","issue":12,"head":head,
                        "purpose":"iterate","unit":"demo"}}}),
                    ),
                ] {
                    record[field] = value;
                }
                if n >= count {
                    // A control seat is addressed by its name.
                    let named = |row: &mut Value, parts: &str, key: &str| {
                        row.as_object_mut().unwrap().remove(parts);
                        row[key] = desk["name"].clone();
                    };
                    named(&mut record, "notify_parts", "notify");
                    named(&mut record["asked"]["request"]["env"], "seat_parts", "seat");
                }
                builder.doc_create(&record_of(n), record).await.unwrap();
                asks.push(json!({"kind":"build","id":ask,"ref":id,"purpose":"iterate",
                "expected":"build","turn":"20261217T000000Z-gone",
                "task":{"repo":"demo","issue":12}}));
                ids.push(json!(ask));
                let about = json!({"repo":"demo","issue":12,"ask":ask});
                let reply = Draft::new("note.build", summary)
                    .id(format!("built-{n}"))
                    .about(serde_json::from_value(about).unwrap());
                builder.send_note_to(&seat, reply).await.unwrap();
                replies.push(bridge.fetch(&format!("built-{n}")).await.unwrap().unwrap());
            }
            let mut handed: Value = serde_json::from_str(include_str!(
                "../../../contracts/bridge/doc.bridge.handoff.v1.examples/ok/record.json"
            ))
            .unwrap();
            let olds = asks.split_off(count);
            ids.truncate(count);
            handed["role"]["asked"] = json!(ids);
            let turn = handed["role"]["turn"].clone();
            let handoff = work::handoff_doc(name);
            let first = bridge.doc_create(&handoff, handed).await.unwrap();
            let away = json!({"seat":own,"repo":"demo","issue":12,"asks":asks,"bindings":[],
            "turns":[],"handoff":{"revision":first.0,"turn":turn}});
            bridge
                .doc_create(&seat::document(name), away)
                .await
                .unwrap();
            if older > 0 {
                let value = json!({"seat":desk,"asks":olds,"topics":[own]});
                let key = seat::document("desk");
                bridge.doc_create(&key, value).await.unwrap();
            }
            let senders = replies::Senders::built().unwrap();
            // Each bridge is a process of its own: it shares no lock with another.
            let ways = (0..count + older)
                .map(|n| {
                    Arc::new(Ways {
                        bus: Bus {
                            hub: Arc::new(connect(&format!("bridge.host-{n}"))),
                            contracts: contracts.clone(),
                            publications: Default::default(),
                            bound: Default::default(),
                            senders: senders.clone(),
                            link: None,
                        },
                        // No way of these takes a seat's lock.
                        data: Default::default(),
                        tree: Arc::new(ScriptedTree(Arc::new(|_| (0, Value::Null)))),
                        shown: Default::default(),
                        waiting: Default::default(),
                    })
                })
                .collect();
            Self {
                name,
                hub: p.hub.clone(),
                bridge,
                builder,
                replies,
                ways,
            }
        }

        async fn seat(&self) -> Doc {
            let key = seat::document(self.name);
            self.bridge.doc_get(&key).await.unwrap().unwrap()
        }

        async fn moves(&self, n: usize) -> bool {
            self.starts(n).await.unwrap()
        }

        /// The bridge `n` moves the reply `n`, on its own.
        fn starts(&self, n: usize) -> tokio::task::JoinHandle<bool> {
            let (ways, msg) = (self.ways[n].clone(), self.replies[n].clone());
            let (mark, name) = (format!("doc.bridge.move-way.r{n}"), self.name);
            tokio::spawn(async move { ways.release_at(&mark, name, &msg).await.unwrap() })
        }

        /// [`Self::starts`], held as it has proven its reply and read the seat.
        async fn held(&self, n: usize) -> (kit::hub::memory::Gate, tokio::task::JoinHandle<bool>) {
            let gate = self.hub.gate(&format!("create:doc.bridge.move-way.r{n}"));
            let run = self.starts(n);
            gate.reached().await;
            (gate, run)
        }

        /// What `fresh` does to every build, or as it was before.
        async fn replace(&self, by: Option<Value>) {
            for n in 0..self.replies.len() {
                let doc = self.builder.doc_get(&record_of(n)).await.unwrap().unwrap();
                let mut next = doc.value;
                match &by {
                    Some(by) => next["replaced"] = by.clone(),
                    None => drop(next.as_object_mut().unwrap().remove("replaced")),
                }
                let at = doc.revision;
                self.builder
                    .doc_update(&record_of(n), next, at)
                    .await
                    .unwrap();
            }
        }

        async fn bind(&self, more: impl FnOnce(&mut Value)) {
            let doc = self.seat().await;
            let mut next = doc.value;
            next["bindings"] = json!([{"number":1,"host":"host-0","account":"login",
                "model":"model-a","level":"task-only","proven":true,"step":"seeded"}]);
            more(&mut next);
            let key = seat::document(self.name);
            self.bridge
                .doc_update(&key, next, doc.revision)
                .await
                .unwrap();
        }

        /// The revisions of the handoff after the one that the seat names.
        async fn since(&self) -> usize {
            let doc = self.seat().await;
            let named = doc.value["handoff"]["revision"].as_u64().unwrap();
            self.after(named)
        }

        fn after(&self, revision: u64) -> usize {
            let (writes, handoff) = (self.hub.writes(), work::handoff_doc(self.name));
            let of = writes.iter().filter(|w| w.name == handoff);
            of.filter(|w| w.revision.0 > revision).count()
        }

        async fn handoff(&self) -> Doc {
            let key = work::handoff_doc(self.name);
            self.bridge.doc_get(&key).await.unwrap().unwrap()
        }

        /// The document of the seat, as a bridge opens it.
        fn document(&self) -> Document {
            Arc::new(tokio::sync::Mutex::new(Record {
                name: seat::document(self.name),
                revision: None,
                value: Value::Null,
                lease: None,
                writing: None,
            }))
        }

        /// What starts a turn: the rules in force.
        async fn rules(&self) -> u64 {
            let rules = self.hub.connect("rules");
            rules.doc_create(RULES, json!({})).await.unwrap().0
        }

        async fn begin(&self, job: &mut Job, note: Option<&Message>, rules: u64) {
            let begun = work::begin(
                &self.ways[0].bus,
                &self.document(),
                job,
                note,
                rules,
                None,
                &Default::default(),
            )
            .await
            .unwrap();
            assert!(matches!(begun, work::Begun::Started));
        }

        /// Every reply was moved: no wait is left, and the handoff is as it was.
        async fn over(&self, handoff: &Value) {
            let doc = self.seat().await.value;
            assert_eq!(doc["asks"], json!([]));
            assert_eq!(doc["handoff"], *handoff);
            assert_eq!(self.since().await, 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn expired_reply_resumes_release_before_or_after_the_mark() {
        for cut in [true, false] {
            let m = Moves::of(TOPIC, 0, 1).await;
            let ways = &m.ways[0];
            let key = seat::document("desk");
            let mut desk = m.bridge.doc_get(&key).await.unwrap().unwrap();
            desk.value["serving"] = json!("first");
            let at = m
                .bridge
                .doc_update(&key, desk.value.clone(), desk.revision)
                .await
                .unwrap();
            let body = json!({"way":"move","reason":"stuck","item":{"id":"built-0","at":"none"},
                "value":{"kind":"worker","role":"impl","repo":"demo","issue":12}});
            let ov: Override = serde_json::from_value(body.clone()).unwrap();
            let (env, body) = Draft::new("req.bridge.override", body)
                .id("r1")
                .stamp("operator", m.bridge.clock().as_ref());
            let req = Message {
                env,
                body,
                place: kit::Place::new("requests", 1),
            };
            let mark = "doc.bridge.move-way.r1";
            if cut {
                m.hub.cut(mark, 0);
            }
            assert!(ways.go(&req, &ov).await.is_none());
            assert_eq!(m.bridge.doc_get(mark).await.unwrap().is_none(), cut);
            m.hub.remove(&m.replies[0].place);
            assert!(ways.go(&req, &ov).await.is_none());
            assert_eq!(
                m.bridge.doc_get(mark).await.unwrap().unwrap().value["ask"],
                "ask-0"
            );
            assert_eq!(m.bridge.doc_get(&key).await.unwrap().unwrap().revision, at);
            desk.value.as_object_mut().unwrap().remove("serving");
            m.bridge.doc_update(&key, desk.value, at).await.unwrap();
            for _ in 0..2 {
                let Some(WayOutcome::Done(change)) = ways.go(&req, &ov).await else {
                    panic!("unfinished move");
                };
                assert_eq!(change.set_aside, ["the wait of desk for ask-0"]);
                assert_eq!(
                    m.bridge.doc_get(&key).await.unwrap().unwrap().value["asks"],
                    json!([])
                );
            }
        }
    }

    /// Five bridges move a reply each of one worker, and none of their last looks holds.
    /// They write no handoff, now or as they are tried again.
    #[tokio::test(start_paused = true)]
    async fn bridges_that_move_replies_of_one_worker_write_no_handoff() {
        let m = Moves::new(5).await;
        let handoff = m.seat().await.value["handoff"].clone();
        for _ in 0..2 {
            let mut tries = Vec::new();
            for n in 0..5 {
                tries.push(m.held(n).await);
            }
            let by = json!({"by":"20261217-030000-bbbbbb","override":"override-1"});
            m.replace(Some(by)).await;
            for (gate, run) in tries {
                gate.open();
                assert!(!run.await.unwrap());
            }
            assert_eq!(m.since().await, 0);
            m.replace(None).await;
        }
        for n in 0..5 {
            assert!(m.moves(n).await);
        }
        m.over(&handoff).await;
    }

    /// Bridges that read the seat before, between and after two other moves go on once a
    /// bind has written it again: what they read is old, and none restores a handoff.
    #[tokio::test(start_paused = true)]
    async fn bridges_that_read_the_worker_before_other_moves_restore_no_handoff() {
        let m = Moves::new(7).await;
        let handoff = m.seat().await.value["handoff"].clone();
        let mut tries = vec![m.held(0).await, m.held(2).await];
        assert!(m.moves(5).await);
        tries.push(m.held(1).await);
        tries.push(m.held(3).await);
        assert!(m.moves(6).await);
        tries.push(m.held(4).await);
        m.bind(|_| {}).await;
        // By what each read of the two moves: none, one, none, one, both.
        tries.swap(1, 2);
        for (gate, _) in &tries {
            gate.open();
        }
        for (_, run) in tries {
            assert!(run.await.unwrap());
        }
        m.over(&handoff).await;
    }

    const TURN: &str = "20261219T120000Z-host-0-impl-demo-12-1-1";

    /// The worker runs a turn. Its end, with a handoff that has no model's part.
    async fn runs(m: &Moves) -> TurnOut {
        m.bind(|seat| {
            seat["turn"] = json!({"id":TURN,"started_at":"20261219T120000Z",
                "notes":["note-1"],"end_id":"evt-1","binding":1,
                "start":{"phase":"started","id":TURN,"host":"host-0","seat":seat["seat"],
                    "role":"implementor","family":"claude","started_at":"20261219T120000Z",
                    "can_write":false,"notes":[{"id":"note-1"}],
                    "task":{"repo":"demo","issue":12},"binding":1}});
        })
        .await;
        let mut out = TurnOut::failed("crashed");
        let head = "2222222222222222222222222222222222222222";
        out.result = json!({"handoff":{"role":{"turn":TURN,"head":head,"asked":[]}}});
        out
    }

    fn config(name: &str, role: &str) -> SeatConfig {
        SeatConfig {
            name: name.into(),
            role: role.into(),
            binding: json!({"number":1,"host":"host-0"}),
            text: String::new(),
        }
    }

    /// The asks that the turn is told of.
    fn told(job: &Job) -> Value {
        job.request["handoff"]["record"]["role"]["asked"].clone()
    }

    /// The turn that ended names the one handoff that it wrote after `first`.
    async fn wrote_one(m: &Moves, first: &Value) {
        let doc = m.seat().await.value;
        assert!(doc.get("turn").is_none());
        assert_eq!(doc["handoff"]["turn"], TURN);
        assert_eq!(m.since().await, 0);
        let live = m.handoff().await;
        assert_eq!(live.revision.0, doc["handoff"]["revision"]);
        assert_eq!(live.value["role"]["turn"], TURN);
        assert_eq!(live.value["model"]["next"], "Ready build.");
        assert_eq!(m.after(first["revision"].as_u64().unwrap()), 1);
    }

    /// A turn has written its handoff and not named it yet, and five replies are moved.
    /// Its end finds another list of asks, and names the handoff that it wrote.
    #[tokio::test(start_paused = true)]
    async fn a_turn_that_ends_while_replies_move_writes_its_handoff_once() {
        let m = Moves::new(5).await;
        let first = m.seat().await.value["handoff"].clone();
        let out = runs(&m).await;
        let wrote = m.hub.gate(&format!("wrote:{}", work::handoff_doc(NAME)));
        let (bus, doc) = (m.ways[0].bus.clone(), m.document());
        let ending =
            tokio::spawn(async move { work::finish(&bus, &doc, (TURN, TURN), &out, true).await });
        wrote.reached().await;
        for n in 0..5 {
            assert!(m.moves(n).await);
        }
        assert_eq!(m.since().await, 1);
        wrote.open();
        assert!(ending.await.unwrap().unwrap());
        assert_eq!(m.seat().await.value["asks"], json!([]));
        wrote_one(&m, &first).await;
    }

    /// The hub goes away between the turn's handoff and its end, again and again.
    #[tokio::test(start_paused = true)]
    async fn an_end_that_is_tried_again_writes_its_handoff_once() {
        let m = Moves::new(1).await;
        let first = m.seat().await.value["handoff"].clone();
        let out = runs(&m).await;
        let (bus, doc) = (&m.ways[0].bus, m.document());
        for _ in 0..5 {
            m.hub.cut(&seat::document(NAME), 0);
            assert!(
                work::finish(bus, &doc, (TURN, TURN), &out, true)
                    .await
                    .is_err()
            );
            assert_eq!(m.since().await, 1);
        }
        assert!(
            work::finish(bus, &doc, (TURN, TURN), &out, true)
                .await
                .unwrap()
        );
        wrote_one(&m, &first).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_implementors_request_and_saved_turn_take_the_same_flow() {
        let m = Moves::new(1).await;
        m.bind(|_| {}).await;
        let rules = m.rules().await;
        let cfg = config(NAME, "implementor");
        let value = m.seat().await.value;
        let bus = &m.ways[0].bus;
        let msg = &m.replies[0];
        let document = json!({"flow":[
            {"id":"other","when":{"repo":["other"]},"steps":{"ready":{"needs":[]}}}
        ]});
        let order = work::Order {
            cfg: &cfg,
            value: &value,
            control: None,
            note: Some((msg, 1)),
            owing: None,
            ready: None,
            again: false,
            rules,
            document: &document,
        };
        let job = order.job(bus).await.unwrap().unwrap();
        assert!(job.request.get("flow").is_none());
        assert!(job.turn.get("flow").is_none());
        assert!(job.request.get("override").is_none());
        assert!(
            waiver(bus, &value, &document["waivers"])
                .await
                .unwrap()
                .is_none()
        );

        let mut matching = document.clone();
        matching["flow"][0]["when"]["repo"] = json!(["d*"]);
        let order = work::Order {
            document: &matching,
            ..order
        };
        let mut job = order.job(bus).await.unwrap().unwrap();
        let rule = json!({"id":"other","rev":0,"needs":[]});
        assert_eq!(job.request["flow"], rule);
        m.begin(&mut job, Some(msg), rules).await;
        assert_eq!(m.seat().await.value["turn"]["flow"], rule);
    }

    /// The stored handoff lists each wait that a move ended. A turn is told of those
    /// that the seat's document has as the turn starts.
    #[tokio::test(start_paused = true)]
    async fn a_turn_is_told_of_no_wait_that_a_move_ended() {
        let m = Moves::new(5).await;
        m.bind(|_| {}).await;
        let rules = m.rules().await;
        assert!(m.moves(0).await);
        let cfg = config(NAME, "implementor");
        let value = m.seat().await.value;
        let order = work::Order {
            cfg: &cfg,
            value: &value,
            control: None,
            note: Some((&m.replies[2], 1)),
            owing: None,
            ready: None,
            again: false,
            rules,
            document: &Value::Null,
        };
        let bus = &m.ways[0].bus;
        let mut job = order.job(bus).await.unwrap().unwrap();
        assert_eq!(told(&job), json!(["ask-1", "ask-2", "ask-3", "ask-4"]));
        // This one lands between the two.
        assert!(m.moves(1).await);
        let (msg, free) = (Some(&m.replies[2]), Default::default());
        let begun = work::begin(bus, &m.document(), &mut job, msg, rules, None, &free).await;
        assert!(matches!(begun.unwrap(), work::Begun::Started));
        assert_eq!(told(&job), json!(["ask-2", "ask-3", "ask-4"]));
        assert_eq!(m.since().await, 0);
        let stored = m.handoff().await.value;
        let all = json!(["ask-0", "ask-1", "ask-2", "ask-3", "ask-4"]);
        assert_eq!(stored["role"]["asked"], all);
    }

    /// The run alone of a turn that a restart cut short starts with no admission. A move
    /// lands between its request and its write: the request lists the ended wait no more.
    #[tokio::test(start_paused = true)]
    async fn a_run_alone_is_told_of_no_wait_that_a_move_ended() {
        let m = Moves::new(3).await;
        runs(&m).await;
        m.bind(|seat| seat["turn"]["round"] = json!(true)).await;
        let rules = m.rules().await;
        let (cfg, doc) = (config(NAME, "implementor"), m.document());
        let free = Default::default();
        let save = m.hub.gate(&format!("put:{}", seat::document(NAME)));
        let mut starting = std::pin::pin!(work::first(&m.ways[0].bus, &doc, &cfg, rules, &free));
        tokio::select! {
            () = save.reached() => {}
            _ = &mut starting => panic!("the run alone saves nothing"),
        }
        assert!(m.moves(0).await);
        save.open();
        let (id, job) = starting.await.unwrap().unwrap();
        assert_eq!(id, TURN);
        assert_eq!(told(&job), json!(["ask-1", "ask-2"]));
        let turn = m.seat().await.value["turn"].clone();
        assert_eq!(turn["first"]["id"], json!(job.id));
        assert_eq!(m.since().await, 0);
    }

    /// The stop comes after the request of a run alone is made, or as its write loses to a
    /// move: neither leaves a run in the document.
    #[tokio::test(start_paused = true)]
    async fn a_run_alone_does_not_start_after_a_stop() {
        for retried in [false, true] {
            let m = Moves::new(3).await;
            runs(&m).await;
            m.bind(|seat| seat["turn"]["round"] = json!(true)).await;
            let rules = m.rules().await;
            let (cfg, doc) = (config(NAME, "implementor"), m.document());
            let free = Default::default();
            let mut bus = m.ways[0].bus.clone();
            let link = outage::Link::new(bus.hub.clone(), Default::default());
            bus.link = Some(link.clone());
            let save = m.hub.gate(&format!("put:{}", seat::document(NAME)));
            if !retried {
                link.stop();
            }
            let mut starting = std::pin::pin!(work::first(&bus, &doc, &cfg, rules, &free));
            if retried {
                tokio::select! {
                    () = save.reached() => {}
                    _ = &mut starting => panic!("the run alone saves nothing"),
                }
                assert!(m.moves(0).await);
                link.stop();
                save.open();
            }
            assert!(starting.await.unwrap().is_none(), "{retried}");
            assert!(m.seat().await.value["turn"].get("first").is_none());
        }
    }

    /// Replies to two older asks of the control seat take turns to start its topic's turn,
    /// and each start loses its save to a move of a reply of the topic's own. No start
    /// writes a handoff: neither those, nor the one that goes through.
    #[tokio::test(start_paused = true)]
    async fn starts_that_lose_to_moves_write_no_handoff() {
        let m = Moves::of(TOPIC, 5, 2).await;
        // The bridge of the topic is none of those that move.
        m.bind(|seat| seat["bindings"][0]["host"] = json!("host-5"))
            .await;
        let handoff = m.seat().await.value["handoff"].clone();
        let rules = m.rules().await;
        let (desk, mut cfg) = (config("desk", "designer"), config(TOPIC, "designer"));
        cfg.binding["host"] = json!("host-5");
        let key = seat::document("desk");
        let own = m.bridge.doc_get(&key).await.unwrap().unwrap().value;
        let parent = Some((key.as_str(), &own));
        let (bus, doc, free) = (&m.ways[5].bus, m.document(), Default::default());
        let start = async |reply: usize| {
            let (value, msg) = (m.seat().await.value, &m.replies[reply]);
            let order = work::Order {
                cfg: &cfg,
                value: &value,
                control: Some((&desk, own["topics"].clone())),
                note: Some((msg, 1)),
                owing: None,
                ready: None,
                again: false,
                rules,
                document: &Value::Null,
            };
            let mut job = order.job(bus).await.unwrap().unwrap();
            let begun = work::begin(bus, &doc, &mut job, Some(msg), rules, parent, &free).await;
            (begun.unwrap(), told(&job))
        };
        for (n, reply) in [5, 6, 5, 6, 5].into_iter().enumerate() {
            let save = m.hub.gate(&format!("put:{}", seat::document(TOPIC)));
            let mut starting = std::pin::pin!(start(reply));
            tokio::select! {
                () = save.reached() => {}
                _ = &mut starting => panic!("start {n} saves nothing"),
            }
            assert!(m.moves(n).await);
            save.open();
            let (begun, asked) = starting.await;
            assert!(matches!(begun, work::Begun::Not));
            let left = (n..5).chain([reply]).map(|n| format!("ask-{n}"));
            assert_eq!(asked, left.collect::<Value>());
        }
        assert_eq!(m.since().await, 0);
        let (begun, asked) = start(6).await;
        assert!(matches!(begun, work::Begun::Started));
        assert_eq!(asked, json!(["ask-6"]));
        m.over(&handoff).await;
    }

    const HEAD: &str = "1111111111111111111111111111111111111111";

    fn grant(now: Time) -> Value {
        json!({"repo":"demo","issue":12,"head":HEAD,"proof":"tested-alone",
            "until":utc_stamp(now + chrono::Duration::minutes(1)),
            "set":{"rev":7,"by":"operator","reason":"broken runner","at":utc_stamp(now)}})
    }

    fn waiting_build(seat: &mut Value) {
        seat["asks"] = json!([{"id":"ask-0","turn":TURN,"ref":build_of(0),
            "kind":"build","purpose":"ready","expected":"release","head":HEAD,
            "task":{"repo":"demo","issue":12}}]);
    }

    #[test]
    fn only_a_live_grant_for_this_wait_can_start_ready() {
        let now = kit::clock::parse_stamp("20261230T000000Z").unwrap();
        let mut seat = json!({"seat":seat::parts(NAME).unwrap(),
            "bindings":[{"number":1,"host":"host-0"}]});
        waiting_build(&mut seat);
        assert!(waived(&seat, &Value::Null, now).is_none());
        let grants = json!({"restore":grant(now)});
        let row = waived(&seat, &grants, now).unwrap();
        assert!(still_waived(&seat, &row, now));
        for field in ["repo", "issue", "head", "proof", "until"] {
            let mut wrong = grants.clone();
            wrong["restore"][field] = match field {
                "repo" => json!("other"),
                "issue" => json!(13),
                "head" => json!("2".repeat(40)),
                "proof" => json!("tested"),
                _ => json!(utc_stamp(now)),
            };
            assert!(waived(&seat, &wrong, now).is_none(), "{field}");
        }
        assert!(!still_waived(
            &seat,
            &row,
            now + chrono::Duration::minutes(2)
        ));
        seat["asks"][0]["purpose"] = json!("iterate");
        assert!(!still_waived(&seat, &row, now));
        waiting_build(&mut seat);
        seat["asks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"kind":"test","id":"another"}));
        assert!(!still_waived(&seat, &row, now));
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiver_starts_one_recorded_override_and_only_success_retires_the_wait() {
        let m = Moves::new(1).await;
        m.bind(waiting_build).await;
        let bus = &m.ways[0].bus;
        let value = m.seat().await.value;
        let state = m.hub.connect("state");
        state
            .doc_create(
                "doc.state.task.demo.12",
                json!({"repo":"demo","issue":12,
            "labels":["complexity:complex","risk:low","urgent"]}),
            )
            .await
            .unwrap();
        let document = json!({"waivers":{"restore":grant(bus.hub.clock().now())},
            "flow":[{"id":"urgent","when":{"class":["complex"],"risk":["low"],
            "labels":["urg*"]},"steps":{"ready":{"needs":["tested-alone"]}}}]});
        let writer = m.hub.connect("rules");
        let at = writer.doc_create(RULES, document.clone()).await.unwrap();
        let ready = waiver(bus, &value, &document["waivers"])
            .await
            .unwrap()
            .unwrap();
        let cfg = config(NAME, "implementor");
        let order = work::Order {
            cfg: &cfg,
            value: &value,
            control: None,
            note: None,
            owing: None,
            ready: Some(&ready),
            again: false,
            rules: at.0,
            document: &document,
        };
        let mut job = order.job(bus).await.unwrap().unwrap();
        assert_eq!(job.request["flow"]["id"], "urgent");
        assert_eq!(job.request["override"]["head"], HEAD);
        assert!(job.request.get("notes").is_none());
        m.begin(&mut job, None, at.0).await;
        let doc = m.seat().await;
        let mut saved = doc.value;
        let turn = saved["turn"].clone();
        let body = json!({"text":"Ready","override":turn["override"],"rule":turn["flow"]});
        let made = Made::fit(&saved, &mut about(None, HEAD), &body)
            .unwrap()
            .unwrap();
        made.stands(bus).await.unwrap();
        // Ready reached the hub but its turn never returned a result.
        let mut interrupted = saved.clone();
        interrupted["turn"]["prepared"] =
            json!({"writes":false,"session":"none","start_head":HEAD});
        interrupted["turn"]["start"]["start_head"] = json!(HEAD);
        interrupted["turn"]["round"] = json!(false);
        completion::publish_start(bus, &interrupted["turn"])
            .await
            .unwrap();
        let tail = bus.hub.events_tail().await.unwrap().seq;
        interrupted["turn"]["ready_tail"] = json!(tail);
        bus.hub
            .doc_update(&seat::document(NAME), interrupted, doc.revision)
            .await
            .unwrap();
        let event = Draft::new(MADE, body)
            .id(&made.id)
            .from_parts(seat::parts(NAME).unwrap(), "implementor")
            .about(about(None, HEAD))
            .expected_events_tail(tail);
        bus.hub.publish(event).await.unwrap();
        writer.doc_update(RULES, json!({}), at).await.unwrap();
        assert!(made.stands(bus).await.is_err());
        work::recover(bus, &m.document(), &json!({})).await.unwrap();
        let recovered = m.seat().await.value;
        assert_eq!(recovered["asks"], json!([]));
        assert_eq!(recovered["overrides"][0]["outcome"], "done");
        assert_eq!(recovered["turns"][0]["body"]["ending"]["kind"], "restart");

        // Compare the two ordinary decisions from the same admitted turn.
        saved.as_object_mut().unwrap().remove("turn");
        let mut refused = saved.clone();
        let mut out = TurnOut::failed("restart");
        decide_ready(&mut refused, &turn, &out, false).unwrap();
        assert_eq!(refused["asks"], value["asks"]);
        assert!(waived(&refused, &document["waivers"], bus.hub.clock().now()).is_none());
        out.ending = None;
        out.result = json!({"messages":[{"kind":MADE}]});
        decide_ready(&mut saved, &turn, &out, false).unwrap();
        assert_eq!(saved["asks"], json!([]));
        let record = &saved["overrides"][0];
        assert_eq!(record["outcome"], "done");
        assert_eq!(
            record["grant"]["set"],
            document["waivers"]["restore"]["set"]
        );
        assert_eq!(record["turn"], turn["id"]);
        assert_eq!(recovered["overrides"], saved["overrides"]);
    }

    /// The implementor's document while the turn of the override `r1` runs.
    fn asked(pr: Option<u64>) -> Value {
        let mut row = json!({"request":"r1","way":READY,"head":HEAD,"life":0});
        if let Some(pr) = pr {
            row["pr"] = json!(pr);
        }
        json!({"seat":seat::parts(NAME).unwrap(),"overrides":[row],"turn":{"override":"r1"}})
    }

    fn about(pr: Option<u64>, head: &str) -> About {
        About {
            repo: Some("demo".into()),
            issue: Some(12),
            pr,
            head: Some(head.into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_ready_that_the_override_did_not_name_is_not_fit() {
        let (seat, body) = (asked(Some(44)), json!({"override":"r1"}));
        // Roles knew no pull request: it is named here.
        let mut of = about(None, HEAD);
        assert!(Made::fit(&seat, &mut of, &body).unwrap().is_some());
        assert_eq!(of.pr, Some(44));
        let other = "2222222222222222222222222222222222222222";
        for (seat, mut of, body) in [
            (&seat, about(Some(43), HEAD), &body),
            (&seat, about(Some(44), other), &body),
            (&seat, about(Some(44), HEAD), &json!({"override":"r2"})),
            (&seat, about(Some(44), HEAD), &json!({})),
            (&asked(None), about(Some(44), HEAD), &body),
        ] {
            let error = Made::fit(seat, &mut of, body).err().unwrap();
            assert!(error.is::<Unfit>(), "{error:#}");
        }
        let plain = json!({"turn":{}});
        let none = Made::fit(&plain, &mut about(None, HEAD), &json!({}));
        assert!(none.unwrap().is_none());
    }

    /// The pull request moved while the turn was queued, and another message has the id.
    #[tokio::test(start_paused = true)]
    async fn a_ready_goes_out_only_for_what_stands_and_is_known_by_what_it_is() {
        let m = Moves::new(0).await;
        let contracts = Arc::new(Mutex::new(
            Contracts::open(&["../../contracts".into()]).unwrap(),
        ));
        let bus = Bus {
            hub: Arc::new(m.bridge),
            contracts,
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let state = m.hub.connect("state");
        let name = "doc.state.pr.demo.44";
        let mut pr = json!({"repo":"demo","number":44,"head":HEAD,
            "task":{"repo":"demo","issue":12}});
        let at = state.doc_create(name, pr.clone()).await.unwrap();
        let made = |request: &str| {
            let mut seat = asked(Some(44));
            seat["overrides"][0]["request"] = json!(request);
            Made::of(&seat, &seat["overrides"][0]).unwrap()
        };
        made("r1").stands(&bus).await.unwrap();
        pr["head"] = json!("2222222222222222222222222222222222222222");
        state.doc_update(name, pr, at).await.unwrap();
        let moved = made("r1").stands(&bus).await.unwrap_err();
        assert!(moved.is::<Unfit>(), "{moved:#}");

        assert!(!made("r1").sent(&bus).await.unwrap());
        for (request, of, ours) in [("r1", 44, true), ("r2", 43, false)] {
            let made = made(request);
            let ready = Draft::new(MADE, json!({"text":"Ready","override":request}))
                .id(&made.id)
                .about(about(Some(of), HEAD))
                .from_parts(seat::parts(NAME).unwrap(), "implementor");
            bus.hub.publish(ready).await.unwrap();
            let sent = made.sent(&bus).await;
            assert_eq!(sent.is_ok_and(|sent| sent), ours, "{request}");
        }
        // One that the bridge may not read is another's too: the way is refused, and
        // not asked again for ever.
        m.hub.reads("bridge", &[]);
        let denied = made("r1").sent(&bus).await.unwrap_err();
        assert!(denied.is::<Unfit>(), "{denied:#}");
    }

    /// A hub on which each read of a document fails in one way, and a look for a message
    /// ends in one. Nothing else works.
    struct Fails(fn() -> HubError, fn() -> kit::hub::Result<Option<Message>>);

    #[async_trait::async_trait]
    impl Hub for Fails {
        fn identity(&self) -> &str {
            "bridge.one"
        }
        fn host(&self) -> Option<&str> {
            Some("one")
        }
        fn clock(&self) -> Arc<dyn kit::Clock> {
            Arc::new(kit::ScriptedClock::at_epoch())
        }
        async fn publish(&self, _: Draft) -> kit::hub::Result<kit::SendReceipt> {
            unimplemented!()
        }
        async fn send_note(&self, _: &str, _: Draft) -> kit::hub::Result<kit::SendReceipt> {
            unimplemented!()
        }
        async fn send_note_to(&self, _: &Seat, _: Draft) -> kit::hub::Result<kit::SendReceipt> {
            unimplemented!()
        }
        async fn request(&self, _: Draft, _: Time) -> kit::hub::Result<kit::Answer> {
            unimplemented!()
        }
        async fn requests(&self, _: &str) -> kit::hub::Result<kit::Deliveries> {
            unimplemented!()
        }
        async fn pass(&self, _: &Message, _: &str) -> kit::hub::Result<kit::SendReceipt> {
            unimplemented!()
        }
        async fn answer(&self, _: &Message, _: Value) -> kit::hub::Result<()> {
            unimplemented!()
        }
        async fn consume(&self, _: &str, _: &[String]) -> kit::hub::Result<kit::Deliveries> {
            unimplemented!()
        }
        async fn fetch(&self, _: &str) -> kit::hub::Result<Option<Message>> {
            (self.1)()
        }
        async fn settled(&self, _: &str, _: &str, _: &kit::Place) -> kit::hub::Result<bool> {
            unimplemented!()
        }
        async fn doc_get(&self, _: &str) -> kit::hub::Result<Option<Doc>> {
            Err((self.0)())
        }
        async fn doc_get_at(&self, _: &str, _: Revision) -> kit::hub::Result<Option<Doc>> {
            unimplemented!()
        }
        async fn doc_create(&self, _: &str, _: Value) -> kit::hub::Result<Revision> {
            unimplemented!()
        }
        async fn doc_update(&self, _: &str, _: Value, _: Revision) -> kit::hub::Result<Revision> {
            unimplemented!()
        }
        async fn doc_watch(&self, _: &str) -> kit::hub::Result<kit::Revisions> {
            unimplemented!()
        }
        async fn doc_keys(&self, _: &str) -> kit::hub::Result<Vec<String>> {
            unimplemented!()
        }
    }

    /// Ask `hub` for the `ready` r1 of demo#12, once.
    async fn asks_ready(hub: Arc<dyn Hub>) -> Option<WayOutcome> {
        let data = tempfile::tempdir().unwrap();
        asks_ready_in(hub, data.path()).await
    }

    async fn asks_ready_in(hub: Arc<dyn Hub>, data: &std::path::Path) -> Option<WayOutcome> {
        ask_ready(&ways_in(hub, data)).await
    }

    fn ways_in(hub: Arc<dyn Hub>, data: &std::path::Path) -> Ways {
        let contracts = Contracts::open(&["../../contracts".into()]).unwrap();
        Ways {
            bus: Bus {
                hub,
                contracts: Arc::new(Mutex::new(contracts)),
                publications: Default::default(),
                bound: Default::default(),
                senders: Default::default(),
                link: None,
            },
            data: data.into(),
            tree: Arc::new(ScriptedTree(Arc::new(|_| (0, Value::Null)))),
            shown: Default::default(),
            waiting: Default::default(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn replay_after_note_expiry_uses_the_completed_override() {
        for way in [DROP, MOVE] {
            let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let ways = ways_in(p.connect("bridge.first"), dir.path());
            let hub = &ways.bus.hub;
            let sender = p.connect(&p.identity("builder"));
            let draft = Draft::new("note.assign", json!({"text":"work"}))
                .id("one")
                .about(About {
                    repo: Some("demo".into()),
                    issue: Some(12),
                    ..Default::default()
                });
            let sent = sender.send_note("desk", draft).await.unwrap();
            let mut body = json!({"way":way,"reason":"stuck","item":{"id":"one","at":"none"}});
            if way == MOVE {
                p.connect("rules")
                    .doc_create(RULES, json!({"seat":[{"name":"other"}]}))
                    .await
                    .unwrap();
                body["value"] = json!({"kind":"control","name":"other"});
            }
            let ov: Override = serde_json::from_value(body.clone()).unwrap();
            let (env, body) = Draft::new("req.bridge.override", body)
                .id("r1")
                .stamp("operator", hub.clock().as_ref());
            let req = Message {
                env,
                body,
                place: kit::Place::new("requests", 1),
            };
            // Call the way directly, so there is no kit receipt to shortcut replay.
            assert!(matches!(
                ways.go(&req, &ov).await,
                Some(WayOutcome::Done(_))
            ));
            let key = dispatch::note_key("one");
            if way == MOVE {
                let mut doc = hub.doc_get(&key).await.unwrap().unwrap();
                doc.value["end"] = json!({"kind":"turn","turn":"20261219T120000Z-other"});
                hub.doc_update(&key, doc.value, doc.revision).await.unwrap();
            }
            let saved = hub.doc_get(&key).await.unwrap().unwrap();
            p.hub.remove(&sent.place);
            let count = p.hub.stored().len();
            for _ in 0..2 {
                assert!(matches!(
                    ways.go(&req, &ov).await,
                    Some(WayOutcome::Done(_))
                ));
                assert_eq!(
                    hub.doc_get(&key).await.unwrap().unwrap().revision,
                    saved.revision
                );
                assert_eq!(p.hub.stored().len(), count);
            }
        }
    }

    async fn ask_ready(ways: &Ways) -> Option<WayOutcome> {
        let body = json!({"way":READY,"reason":"it stands still",
            "item":{"repo":"demo","issue":12,"head":HEAD}});
        let ov: Override = serde_json::from_value(body.clone()).unwrap();
        let draft = Draft::new("req.bridge.override", body).id("r1");
        let (env, body) = draft.stamp("operator", &kit::ScriptedClock::at_epoch());
        let place = kit::Place::new("requests", 1);
        ways.go(&Message { env, body, place }, &ov).await
    }

    fn assert_unread(outcome: Option<WayOutcome>, why: &str) {
        let Some(WayOutcome::Refused(said)) = outcome else {
            panic!("not refused")
        };
        for part in ["cannot be read", why, "`seat-documents`"] {
            assert!(said.contains(part), "{said}");
        }
    }

    fn garbled() -> HubError {
        HubError::Invalid("expected value".into())
    }

    fn away() -> HubError {
        HubError::Unreachable {
            url: "nats://one".into(),
            reason: "closed".into(),
        }
    }

    /// A value that is no JSON is refused, once it is known that no Ready is out. A hub
    /// that is away, for the document or for the Ready, is asked again.
    #[tokio::test(start_paused = true)]
    async fn a_ready_tells_a_document_that_is_no_json_from_a_hub_that_is_away() {
        let refused = asks_ready(Arc::new(Fails(garbled, || Ok(None)))).await;
        assert_unread(refused, "it is no JSON");
        for hub in [Fails(away, || Ok(None)), Fails(garbled, || Err(away()))] {
            assert!(asks_ready(Arc::new(hub)).await.is_none());
        }
    }

    /// Two bridges of one host: the one without the worker's lock asks again.
    #[tokio::test(start_paused = true)]
    async fn a_ready_is_left_to_the_bridge_that_has_the_workers_lock() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let hub = Arc::new(p.hub.connect("bridge.one"));
        let doc = json!({"seat":seat::parts(NAME).unwrap(),"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}]});
        let key = seat::document(NAME);
        let at = hub.doc_create(&key, doc).await.unwrap();
        let data = tempfile::tempdir().unwrap();
        let other = lock::SeatLocks::default();
        let held = other.share(data.path(), NAME).unwrap().expect("free");
        let ways = ways_in(hub.clone(), data.path());
        // A write of an earlier try, whose outcome is not known, is not settled either.
        let record = ways.bus.bound.open(NAME);
        {
            let mut record = record.lock().await;
            seat::read(&ways.bus, &mut record).await.unwrap();
            record.writing = Some(PendingWrite {
                value: record.value.clone(),
                fence_pending: false,
            });
        }
        assert!(ask_ready(&ways).await.is_none());
        assert_eq!(hub.doc_get(&key).await.unwrap().unwrap().revision, at);
        assert!(record.lock().await.writing.is_some());
        drop(held);
        ask_ready(&ways).await;
        let live = hub.doc_get(&key).await.unwrap().unwrap().value;
        assert_eq!(live["overrides"][0]["request"], "r1");
        assert!(other.share(data.path(), NAME).unwrap().is_some());
    }

    /// The contract takes the document, and it is of another seat. Its row for this request
    /// waits, and its task is over: the row is not settled there.
    #[tokio::test(start_paused = true)]
    async fn a_ready_writes_nothing_on_the_document_of_another_seat() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let hub = p.hub.connect("bridge.one");
        let row = json!({"request":"r1","way":READY,"head":HEAD,"life":0});
        let other = json!({"seat":{"kind":"worker","role":"impl","repo":"demo","issue":13},
            "repo":"demo","issue":13,"cleared":true,"overrides":[row],
            "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}]});
        let key = seat::document(NAME);
        let at = hub.doc_create(&key, other.clone()).await.unwrap();
        let contracts = Contracts::open(&["../../contracts".into()]);
        let wrong = contracts.unwrap().check_value("doc.bridge.seat.v2", &other);
        assert!(wrong.is_empty(), "{wrong:?}");

        let outcome = asks_ready(Arc::new(p.hub.connect("bridge.one"))).await;
        assert_unread(outcome, "it is of another seat");
        let live = hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!((live.revision, &live.value), (at, &other));

        // The Ready went out before the document went bad, and the request is given again.
        let mine = asked(None);
        let made = Made::of(&mine, &mine["overrides"][0]).unwrap();
        let ready = Draft::new(MADE, json!({"text":"Ready","override":"r1"}))
            .id(&made.id)
            .about(about(None, HEAD))
            .from_parts(seat::parts(NAME).unwrap(), "implementor");
        hub.publish(ready).await.unwrap();
        let outcome = asks_ready(Arc::new(p.hub.connect("bridge.one"))).await;
        let Some(WayOutcome::Done(changed)) = outcome else {
            panic!("not done")
        };
        assert_eq!(changed.after, Some(json!({"ready":made.id})));
        let set_aside = format!("the release tests of demo#12 at {HEAD}");
        assert_eq!(changed.set_aside, [set_aside]);
        let live = hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!((live.revision, live.value), (at, other));
    }

    /// The task was over and is opened again: an override of its last life starts nothing.
    #[test]
    fn a_ready_is_of_one_life_of_its_task() {
        let row = json!({"request":"r1","way":READY,"head":HEAD,"life":0});
        let old = json!({"seat":seat::parts(NAME).unwrap(),"repo":"demo","issue":12,
            "cleared":true,"ended":{"seq":3},"overrides":[row],"turns":[],
            "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}]});
        assert!(readies(&old).is_some());
        let request = json!({"worker":old["seat"],"number":2,"host":"one","account":"login",
            "model":"model-a","step":"dec-2","again":true});
        let now = Time::default();
        let next = bindings::bind(Some(&old), &request, "b", "one", true, now).unwrap();
        let bindings::Bind::Write(mut next) = next else {
            panic!("not bound")
        };
        assert_eq!(next["overrides"][0]["outcome"], "refused");
        assert!(readies(&next).is_none());
        // Also one that was not settled.
        next["overrides"][0] = old["overrides"][0].clone();
        assert!(readies(&next).is_none());
        next["overrides"][0]["life"] = json!(2);
        assert!(readies(&next).is_some());
    }

    #[test]
    fn a_v2_trees_key_gives_the_words_of_its_removal() {
        for (key, words) in [
            ("host-a.desk.demo-12", Some(["desk", "demo", "12", ""])),
            (
                "a.r_1.my.repo-x-9-review",
                Some(["r_1", "my.repo-x", "9", "--review"]),
            ),
            ("a.w1.x-review-9", Some(["w1", "x-review", "9", ""])),
            ("host-a=demo=12", None),
            ("host-a=my.big.repo-2=12", None),
        ] {
            assert_eq!(legacy(key), words, "{key}");
        }
    }
}
