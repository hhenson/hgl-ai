//! `req.owner.import`: v2's threads and the old decisions, brought in once (hgl-ai#3980).
//! Nothing goes out for them: no note and no event, since each is on its issue already.
//!
//! An import is known by what it wrote, not by its request, so the same file again changes
//! nothing and one that was stopped goes on. A thread's `doc.owner.opened` has the digest of
//! what came in, and a decision's message has an id made from the decision's.
//!
//! **An open thread stays v2's:** it is marked by a message, no words of v3 are taken for it,
//! and a later file with its answer is written over it. So is one of an answered thread that
//! has got more words in v2. What was put into the thread here stays.

use hgl_ai_kit::{About, Hub, HubError, Revision, Seat, clock::parse_stamp};
use serde::Deserialize;
use serde_json::{Value, to_value};

use crate::{
    event::{Ask, Refused, answer_line, refuse},
    model::{
        self, Decision, DecisionRef, Limits, Link, OPERATOR, OWNER, Priority, Thread, ThreadKind,
        ThreadState, Via, day_title, decision_id, derived, issue_ref, message_id,
    },
    store::{self, Error, OPENED, Opened, THREAD, Taken},
};

/// Who opened a thread that came in, in [`Opened::by`]. No request has such an id.
const BY: &str = "import:";

/// The id of the decision that an import makes of the answer of `thread`.
pub(crate) fn answer_decision(thread: &str) -> String {
    decision_id(&format!("{BY}{thread}"))
}
const MARK: &str = "This is v2's: v2 takes the answer until v2 is retired, and v3 takes none.";

/// `req.owner.import`, whose body its contract accepts.
#[derive(Deserialize)]
struct Old {
    thread: Option<Box<Thread>>,
    decision: Option<Box<Row>>,
}

#[derive(Deserialize)]
struct Row {
    #[serde(flatten)]
    decision: Decision,
    thread: Option<String>,
    day: Option<String>,
    link: String,
}

/// What an import writes, once it is checked.
struct Plan {
    taken: Taken,
    /// The first words of a conversation, or the claim of a thread's id.
    opening: Option<(Opened, Option<Revision>)>,
    record: Option<(Thread, Option<Revision>)>,
    /// The decision that this one replaces, and itself.
    replaces: Option<(DecisionRef, DecisionRef)>,
    /// It is a step on the way ([`step`]): look again after it.
    more: bool,
}

/// Look what the import of `body` would write, and write nothing. `has` gives the thread that
/// has a decision.
async fn plan(
    hub: &dyn Hub,
    body: &Value,
    has: impl Fn(&str) -> Option<String>,
    limits: &Limits,
) -> store::Result<Plan> {
    let old: Old = serde_json::from_value(body.clone()).map_err(|e| refuse(e.to_string()))?;
    match (old.thread, old.decision) {
        (Some(t), None) => thread(hub, *t, limits).await,
        (None, Some(row)) => decision(hub, *row, has).await,
        _ => Err(refuse("it is one thread or one decision").into()),
    }
}

/// Import `body`: each step is done once, however often this runs. What the hub has and cannot
/// be read refuses this row, and holds up no other.
pub async fn take(
    hub: &dyn Hub,
    body: &Value,
    has: impl Fn(&str) -> Option<String>,
    limits: &Limits,
) -> store::Result<Taken> {
    match steps(hub, body, has, limits).await {
        Err(Error::Hub(HubError::Invalid(why))) => Err(refuse(why).into()),
        done => done,
    }
}

async fn steps(
    hub: &dyn Hub,
    body: &Value,
    has: impl Fn(&str) -> Option<String>,
    limits: &Limits,
) -> store::Result<Taken> {
    loop {
        let plan = plan(hub, body, &has, limits).await?;
        let more = plan.more;
        match write(hub, plan, limits).await {
            // Something was written meanwhile: look again.
            Err(Error::Hub(HubError::Conflict { .. })) => {}
            Ok(_) if more => {}
            done => return done,
        }
    }
}

async fn write(hub: &dyn Hub, plan: Plan, limits: &Limits) -> store::Result<Taken> {
    let id = &plan.taken.thread;
    let name = format!("{OPENED}{id}");
    // A new thread begins with its opening, also over one that a stopped import left. For one
    // that is there it comes last: it says that this version is in.
    let new = matches!(plan.record, Some((_, None)));
    let (first, last) = match plan.opening {
        opening if new => (opening, None),
        opening => (None, opening),
    };
    if let Some((opening, revision)) = first {
        store::put(hub, &name, &opening, revision).await?;
    }
    if let Some((mut t, revision)) = plan.record {
        if revision.is_none() {
            store::unplace(hub, &t).await?;
        }
        store::keep(hub, id, &t.bound(limits), revision).await?;
        store::put(hub, &format!("{THREAD}{id}"), &t, revision).await?;
    }
    if let Some((opening, revision)) = last {
        store::put(hub, &name, &opening, revision).await?;
    }
    if let Some((older, newer)) = plan.replaces {
        store::replace(hub, &older, &newer, limits).await?;
    }
    Ok(plan.taken)
}

// ---- Threads ----

async fn thread(hub: &dyn Hub, old: Thread, limits: &Limits) -> store::Result<Plan> {
    let id = old.id.clone();
    if old.partial() {
        let whole = "it is not whole here: take it from `hgl-ai thread show ID --json`";
        return Err(refuse(whole).into());
    }
    // The lander takes no thread whose id says another kind, and one such holds every landing.
    if id.starts_with("q-") != (old.kind == ThreadKind::Question) {
        let why = format!("{id} is not the id of its kind: a question has q-, a conversation c-");
        return Err(refuse(why).into());
    }
    let digest = derived(
        "import",
        &to_value(&old).expect("a thread is JSON").to_string(),
    );
    let by = format!("{BY}{id}");
    let there = store::opened_at(hub, &id).await?;
    let record = store::thread_doc(hub, &id).await?;
    let taken = |repeated| Taken {
        thread: id.clone(),
        repeated,
        decision: None,
    };
    let nothing = |repeated| Plan {
        taken: taken(repeated),
        opening: None,
        record: None,
        replaces: None,
        more: false,
    };
    if there.as_ref().map_or(record.is_some(), |(o, _)| o.by != by) {
        return Err(refuse(format!("{id} is another thread here")).into());
    }
    let same = there
        .as_ref()
        .is_some_and(|(o, _)| o.import.as_ref() == Some(&digest));
    let mut new = whole(old)?;
    // Made before any step is written: it can refuse the file.
    let mut opening = opening(&new, by, digest, !new.is_open())?;
    let (record, revision) = match record {
        None => (new, None),
        Some(_) if same => return Ok(nothing(true)),
        Some((t, revision)) => {
            let is = |t: &Thread| (t.kind, t.title.clone(), t.created_at.clone());
            if is(&t) != is(&new) {
                return Err(
                    refuse(format!("{id} came in before, and is another thread now")).into(),
                );
            }
            let how = there.as_ref().map(|(how, _)| how);
            let v2s = store::is_v2s(hub, &t, how).await?;
            opening.ended |= !v2s;
            // With the messages that the record has dropped. Without them they would come in anew.
            let there = store::all_of(hub, t.clone()).await?;
            if there.partial() {
                let n = there.older;
                return Err(refuse(format!("{id} is not whole on the hub: {n} missing")).into());
            }
            stays(&mut new, &t, there, v2s);
            if let Some(step) = step(&t, &new, limits) {
                return Ok(Plan {
                    record: Some((step, Some(revision))),
                    more: true,
                    ..nothing(false)
                });
            }
            (new, Some(revision))
        }
    };
    let opening = match there {
        Some(_) if same => None,
        there => Some((opening, there.map(|(_, r)| r))),
    };
    Ok(Plan {
        opening,
        record: Some((record, revision)),
        ..nothing(false)
    })
}

/// Keep in `new`, as v2 has the thread now, what was put into it here since it came in.
/// `there` is the whole of `record`, and `v2s` says whether it is still v2's.
///
/// What the record has dropped stays dropped, under the number that it has, and v2's new
/// words go behind what is there: so nothing beside the record changes for a reader before
/// the record is written, wherever an import is stopped.
fn stays(new: &mut Thread, record: &Thread, there: Thread, v2s: bool) {
    let mark = mark_id(&there.id);
    // The operator closed it here, or `new` is of an older file than its end.
    if new.is_open() && !there.is_open() {
        new.state = there.state;
        new.answer = there.answer;
        if !v2s {
            new.messages.retain(|m| m.id.as_deref() != Some(&mark));
        }
    }
    let (mut kept, dropped): (Vec<_>, Vec<_>) = there
        .messages
        .into_iter()
        .partition(|m| m.id.as_deref().is_none_or(|id| record.has(id)));
    kept.retain(|m| m.id.as_deref() != Some(&mark) || new.has(&mark));
    for m in std::mem::take(&mut new.messages) {
        if let Some(old) = kept.iter_mut().find(|old| old.id == m.id) {
            *old = m;
        } else if dropped.iter().all(|old| old.id != m.id) {
            kept.push(m);
        }
    }
    new.messages = kept;
    new.older = record.older;
    // A decision as it was corrected, struck or replaced here. A new one goes behind them, as
    // the first are dropped first, and one that is not in the record yet would be seen.
    let mut decisions = there.decisions;
    for d in std::mem::take(&mut new.decisions) {
        if decisions.iter().all(|old| old.id != d.id) {
            decisions.push(d);
        }
    }
    new.decisions = decisions;
    new.changes = there.changes;
    // v2 has none.
    new.proposals = there.proposals;
    new.projects.extend(there.projects);
    new.updated_at = new.updated_at.clone().max(there.updated_at);
    new.seq = there.seq;
}

/// Where the record cannot keep all of v2's new words at once: `now` with as many of them as
/// it can. So each message is in a record before one is written that drops it, and nothing
/// stands beside the record that a stopped import never brought in.
fn step(now: &Thread, new: &Thread, limits: &Limits) -> Option<Thread> {
    let there = |m: &&model::Message| m.id.as_deref().is_none_or(|id| now.has(id));
    let fresh: Vec<_> = new.messages.iter().skip_while(there).cloned().collect();
    // They stand last, and the record keeps the last ones.
    let kept = |t: &Thread| {
        let mut t = t.clone();
        t.bound(limits);
        t.messages.len()
    };
    let mut n = kept(new);
    if n >= fresh.len() {
        return None;
    }
    loop {
        let mut t = now.clone();
        t.messages.extend_from_slice(&fresh[..n]);
        t.find_projects();
        // The last one is always kept, so this ends.
        let fit = kept(&t).max(1);
        if fit >= n {
            return Some(t);
        }
        n = fit;
    }
}

/// The id of the message that says that a thread is v2's.
pub fn mark_id(thread: &str) -> String {
    derived("v2", thread)
}

/// The thread as v3 has one: ids for its messages, where they were said, a decision for its
/// answer, and its projects.
fn whole(mut t: Thread) -> Result<Thread, Refused> {
    // Its place was in a stream of v2.
    t.seq = 0;
    for (n, m) in (0..).zip(&mut t.messages) {
        m.id.get_or_insert_with(|| message_id(&t.id, n));
        if m.sender == OWNER && m.via.is_none() {
            m.via = m
                .user
                .as_deref()
                .map(|user| match user.starts_with("slack:") {
                    true => Via::Slack,
                    false => Via::Page,
                });
        }
    }
    if let Some(a) = t.answer.as_ref().filter(|_| t.decisions.is_empty()) {
        let said = t.messages.iter().rev();
        let mut said = said.filter(|m| m.sender == OWNER && m.at == a.at);
        let decision = Decision {
            id: answer_decision(&t.id),
            at: a.at.clone(),
            line: answer_line(&t, a),
            by: OWNER.into(),
            message: said.next().and_then(|m| m.id.clone()),
            issue: t.issue.as_deref().and_then(issue_ref),
            replaces: None,
            replaced_by: None,
            struck_at: None,
        };
        t.decisions.push(decision);
    }
    if t.is_open() {
        t.messages
            .push(said(mark_id(&t.id), OPERATOR, &t.updated_at, MARK));
    }
    t.find_projects();
    if t.title.trim().is_empty() {
        return Err(refuse("a thread with no title"));
    }
    Ok(t)
}

fn said(id: String, sender: &str, at: &str, body: &str) -> model::Message {
    model::Message {
        id: Some(id),
        sender: sender.into(),
        user: None,
        handle: None,
        at: at.into(),
        body: body.into(),
        relayed: false,
        outcome: false,
        fate: Default::default(),
        via: None,
        links: vec![],
        unknown: false,
        asks_back: false,
        thread_only: false,
        model: None,
        asked_model: None,
        left_out: false,
    }
}

fn opening(t: &Thread, by: String, digest: String, ended: bool) -> Result<Opened, Refused> {
    let seat = Seat::from_key(&format!("control.{}", t.seat));
    let seat = seat.map_err(|e| refuse(format!("its seat {:?}: {e}", t.seat)))?;
    let about = t.repo_issue().map(|(repo, issue)| About {
        repo: Some(repo),
        issue: Some(issue),
        ..About::default()
    });
    let ask = (t.kind == ThreadKind::Question).then(|| Ask {
        title: t.title.clone(),
        priority: t.priority.unwrap_or(Priority::P3),
        issue: t.issue.clone(),
        context: t.context.clone(),
        question: t.question.clone(),
        options: t.options.clone(),
        suggested: t.suggested.clone(),
        reason: t.reason.clone(),
        example: t.example.clone(),
    });
    Ok(Opened {
        by,
        seat,
        deputy: false,
        about,
        ask,
        import: Some(digest),
        ended,
        release: None,
    })
}

// ---- Decisions ----

async fn decision(
    hub: &dyn Hub,
    row: Row,
    has: impl Fn(&str) -> Option<String>,
) -> store::Result<Plan> {
    let mut d = row.decision;
    let (id, opening) = match (&row.thread, &row.day) {
        (Some(thread), _) => (thread.clone(), None),
        (None, day) => {
            let day = day.as_deref().unwrap_or_default();
            let by = format!("day:{day}");
            let (id, there) = store::conversation(hub, &by).await?;
            let how = Opened {
                by,
                seat: Seat::Control {
                    name: OPERATOR.into(),
                },
                deputy: false,
                about: None,
                ask: None,
                import: None,
                ended: false,
                release: None,
            };
            (id, (!there).then_some((how, None)))
        }
    };
    let of_day = || {
        let day = row.day.as_deref()?;
        Some(Thread {
            id: id.clone(),
            kind: ThreadKind::Conversation,
            title: day_title(day)?,
            issue: None,
            priority: None,
            state: ThreadState::Open,
            seat: OPERATOR.into(),
            created_at: d.at.clone(),
            updated_at: d.at.clone(),
            context: String::new(),
            question: String::new(),
            options: vec![],
            suggested: None,
            reason: String::new(),
            example: String::new(),
            answer: None,
            messages: vec![],
            projects: Default::default(),
            model: None,
            day: Some(day.to_owned()),
            decisions: vec![],
            changes: vec![],
            proposals: vec![],
            seq: 0,
            older: 0,
            cut: false,
        })
    };
    let (mut t, revision) = match store::thread_doc(hub, &id).await? {
        Some((t, revision)) => (t, Some(revision)),
        None => {
            let day = row.day.as_deref().unwrap_or_default();
            let none = match row.thread {
                Some(_) => format!("no thread {id}"),
                None => format!("no day {day:?}"),
            };
            (of_day().ok_or_else(|| refuse(none))?, None)
        }
    };
    if parse_stamp(&d.at).is_none() {
        return Err(refuse(format!("{:?} is no time", d.at)).into());
    }
    let links = [Some(row.link), d.issue.clone()].into_iter().flatten();
    let links = links.map(|to| Link { to, text: None }).collect();
    let line = format!("{}{}: {}", model::DECISION_LINE, d.id, d.line);
    let own = model::Message {
        links,
        ..said(model::decision_message(&d.id), &d.by, &d.at, &line)
    };
    let own_id = own.id.clone().unwrap_or_default();
    let newer = DecisionRef {
        thread: id.clone(),
        id: d.id.clone(),
    };
    let replaces = d.replaces.clone().map(|older| (older, newer.clone()));
    let taken = |repeated| Taken {
        thread: id.clone(),
        repeated,
        decision: Some(newer.id.clone()),
    };
    if let Some(at) = has(&d.id) {
        let there = store::message(hub, &t, &own_id).await?;
        if at != id || there.as_ref() != Some(&own) {
            return Err(refuse(format!("{} is another decision, in {at}", d.id)).into());
        }
        // The mark on the older one can be missing, where the unit was stopped before it.
        return Ok(Plan {
            taken: taken(true),
            opening: None,
            record: None,
            replaces,
            more: false,
        });
    }
    if let Some((older, _)) = &replaces {
        store::replaceable(hub, older).await?;
    }
    let named = match &d.message {
        Some(message) => store::message(hub, &t, message).await?.is_some(),
        None => false,
    };
    if !named {
        d.message = Some(own_id);
    }
    d.replaced_by = None;
    t.updated_at = t.updated_at.max(d.at.clone());
    t.messages.push(own);
    t.decisions.push(d);
    t.find_projects();
    Ok(Plan {
        taken: taken(false),
        opening,
        record: Some((t, revision)),
        replaces,
        more: false,
    })
}
