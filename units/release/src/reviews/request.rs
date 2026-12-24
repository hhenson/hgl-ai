//! Asking for the review of a landing (hgl-ai#4639; the ruling of 24 December on hgl-ai#4524):
//! once its issue is there, the unit asks the coordinator, by `req.coordinator.review.v1`, and
//! writes what the review found on that issue. The request is in the landing's row before it is
//! sent, so a stop between the two sends the same one. Only the coordinator's own answer
//! spends its id.

use anyhow::{Context as _, Result};
use chrono::Duration;
use hgl_ai_kit::{
    Draft, Hub, HubError, Reply, Time,
    clock::{parse_stamp, utc_stamp},
    hub::{About, new_id},
    way::State,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Row, change, key, read};
use crate::{
    ask::{self, Refused},
    issue::{self, Comment},
    redact::line,
    revoked::Revoked,
    schema,
    sources::Landing,
};

/// One request, as it is sent each time.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Request {
    id: String,
    issue: u64,
    head: String,
    /// `main` before the landing.
    base: String,
    /// The places of the receipts with findings at the head, the oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    findings: Vec<u64>,
    /// When the issue was closed by hand after findings, which this request answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closing: Option<String>,
    /// The place of the newest receipt for the issue when it was made: a later one is its.
    after: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tried: Option<Tried>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Tried {
    at: String,
    answer: Answer,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "is", rename_all = "snake_case")]
enum Answer {
    /// Not the coordinator's word: it was silent, or the kit refused the request itself.
    None {
        why: String,
    },
    NotYet {
        why: String,
    },
    Refused {
        why: String,
    },
    Asked {
        decision: String,
    },
    /// The issue was closed before the review was done, which ended it.
    Closed,
}

/// The landing whose review is asked for.
pub struct Follow<'a> {
    pub repo: &'a str,
    pub pr: u64,
    /// The issue that asks for it.
    pub issue: u64,
    pub landing: &'a Landing,
    /// The landing before it, which is the first parent of its merge.
    pub before: Option<&'a str>,
    pub revoked: &'a Revoked,
    /// No landing is known, or may yet be told of, that closed the issue.
    pub settled: bool,
    /// How long an answer may take, and after how long a request is made again.
    pub wait: Duration,
    pub every: Duration,
    /// Whether the coordinator may be asked: it was not silent before in this look.
    pub ask: bool,
}

pub struct Followed {
    /// How the review stands, for `status`.
    pub stands: String,
    /// When to look again.
    pub next: Option<Time>,
    /// The coordinator did not answer.
    pub silent: bool,
}

/// What is to be done about a landing that has no clean review.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Send(Request),
    Wait(Time),
    Rest,
}

/// How far the receipts for the issue came.
struct Came {
    /// The newest one that counts, and whether it is clean.
    newest: Option<(u64, bool)>,
    /// The place of the newest one, whether or not it counts.
    last: u64,
    /// The place of the newest one that a revoked bridge sent, or 0.
    revoked: u64,
    /// Those of the head with findings that count, of whatever task.
    findings: Vec<u64>,
}

impl Came {
    fn of(row: &Row, head: &str, issue: u64, revoked: &Revoked) -> Self {
        let counted = row.counted(head, revoked);
        let own = row.verdicts.iter();
        let own = own.filter(|r| r.head == head && r.issue == issue);
        let gone = own.clone().filter(|r| revoked.covers(&r.by, r.seq));
        let newest = counted.iter().rfind(|r| r.issue == issue);
        Self {
            newest: newest.map(|r| (r.seq, r.clean)),
            last: own.map(|r| r.seq).max().unwrap_or(0),
            revoked: gone.map(|r| r.seq).max().unwrap_or(0),
            findings: counted.iter().filter(|r| !r.clean).map(|r| r.seq).collect(),
        }
    }

    /// The place of the findings that stand.
    fn found(&self) -> Option<u64> {
        self.newest.filter(|(_, clean)| !clean).map(|(seq, _)| seq)
    }

    /// The request has its receipt.
    fn answers(&self, request: &Request) -> bool {
        self.newest.is_some_and(|(seq, _)| seq > request.after)
    }

    /// The request had its receipt, which counts no longer.
    fn lost(&self, request: &Request) -> bool {
        self.revoked > request.after && !self.answers(request)
    }
}

impl Row {
    fn request_for(&self, head: &str, issue: u64) -> Option<&Request> {
        let request = self.request.as_ref();
        request.filter(|r| r.issue == issue && r.head == head)
    }

    /// The issue was closed or opened again: the review that is out has ended. An id that has no
    /// answer yet goes too, since the coordinator can have taken it, and then keeps its answer.
    pub(super) fn give_up(&mut self, issue: u64, at: String) {
        let Some(request) = self.request.as_mut().filter(|r| r.issue == issue) else {
            return;
        };
        let mut own = self.verdicts.iter();
        let came = own.any(|r| r.head == request.head && r.issue == issue && r.seq > request.after);
        let answer = request.tried.as_ref().map(|tried| &tried.answer);
        let out = matches!(
            answer,
            None | Some(Answer::None { .. } | Answer::Asked { .. })
        );
        if out && !came {
            let answer = Answer::Closed;
            request.tried = Some(Tried { at, answer });
        }
    }

    fn next(&self, came: &Came, head: &str, base: &str, of: &Follow<'_>, now: Time) -> Next {
        let closing = self.closing.as_ref().filter(|closing| {
            // One before the findings does not answer them.
            of.settled && came.found().is_some_and(|at| closing.seq > at)
        });
        let closing = closing.map(|closing| closing.at.clone());
        let new = |closing: Option<String>| {
            Next::Send(Request {
                id: new_id(),
                issue: of.issue,
                head: head.to_owned(),
                base: base.to_owned(),
                // The contract has none without the findings that it followed.
                closing: closing.filter(|_| !came.findings.is_empty()),
                findings: came.findings.clone(),
                after: came.last,
                tried: None,
            })
        };
        let Some(last) = self.request_for(head, of.issue) else {
            return match came.found().is_some() && closing.is_none() {
                true => Next::Rest,
                false => new(closing),
            };
        };
        if closing.is_some() && closing != last.closing {
            return new(closing);
        }
        if came.answers(last) {
            return Next::Rest;
        }
        let Some(tried) = &last.tried else {
            return Next::Send(last.clone());
        };
        let due = parse_stamp(&tried.at).map_or(now, |at| at + of.every);
        match &tried.answer {
            Answer::Asked { .. } | Answer::Refused { .. } if came.lost(last) => {
                new(last.closing.clone())
            }
            // Of a closed issue no review stays out: the coordinator had not heard of it yet.
            Answer::Asked { .. } if self.closing.is_none() => Next::Rest,
            Answer::Refused { .. } => Next::Rest,
            _ if now < due => Next::Wait(due),
            Answer::None { .. } => Next::Send(last.clone()),
            Answer::Asked { .. } | Answer::NotYet { .. } | Answer::Closed => {
                new(last.closing.clone())
            }
        }
    }

    fn stands(&self, came: &Came, head: &str, issue: u64) -> String {
        let request = self.request_for(head, issue);
        if came.found().is_some() && request.is_none_or(|r| came.answers(r)) {
            return "The review has findings: it waits for the landing that mends them".into();
        }
        let gone = match came.revoked > came.newest.map_or(0, |(seq, _)| seq) {
            true => "Its receipt came by a bridge that is revoked, and does not count. ",
            false => "",
        };
        let Some(Request { id, tried, .. }) = request else {
            return format!("{gone}The coordinator is not asked for the review yet");
        };
        let Some(Tried { at, answer }) = tried else {
            return format!("{gone}The coordinator is not asked for the review yet");
        };
        let said = match answer {
            Answer::None { why } => format!(
                "The coordinator was asked for the review at {at} (request {id}) and has not \
                 taken it: {why}. It is asked again"
            ),
            Answer::NotYet { why } => {
                format!("Not yet, the coordinator said at {at}: {why}. It is asked again")
            }
            Answer::Refused { why } => {
                format!("The coordinator refused the review for good at {at}: {why}")
            }
            Answer::Asked { decision } => {
                format!("A reviewer is asked for it since {at} (decision {decision})")
            }
            Answer::Closed => {
                let now = match self.closing {
                    Some(_) => "has to be opened again for it",
                    None => "is open again",
                };
                format!(
                    "The issue was closed before its review was done, and {now}. The coordinator \
                     is asked again"
                )
            }
        };
        format!("{gone}{said}")
    }
}

/// Whether what the reviews found is on the issue, after how the review stands. `unwritten` says
/// why something is not there yet.
fn written(counted: &[&super::Receipt], issue: u64, unwritten: Option<&str>) -> String {
    let found = counted.iter().filter(|r| r.issue == issue && !r.clean);
    let found = found.collect::<Vec<_>>();
    if let Some(why) = unwritten {
        return format!(
            ". What it found is not on the issue yet: {why}. The forge adaptor is asked again"
        );
    }
    let declined = found.iter().filter(|r| r.declined);
    let declined = declined.map(|r| r.seq.to_string()).collect::<Vec<_>>();
    match (found.is_empty(), declined.is_empty()) {
        (true, _) => String::new(),
        (false, true) => ". What it found is on the issue".into(),
        (false, false) => format!(
            ". The forge declined the comment with what it found, so that is not on the issue: \
             see the receipt, at EVT {}",
            declined.join(", ")
        ),
    }
}

impl Request {
    fn draft(&self, repo: &str, pr: u64) -> Draft {
        let mut body = json!({ "base": self.base });
        if !self.findings.is_empty() {
            body["findings"] = json!(self.findings);
        }
        if let Some(at) = &self.closing {
            body["closing"] = json!({ "closed_at": at });
        }
        Draft::new("req.coordinator.review", body)
            .id(&self.id)
            .about(About {
                repo: Some(repo.to_owned()),
                issue: Some(self.issue),
                pr: Some(pr),
                head: Some(self.head.clone()),
                ..About::default()
            })
    }
}

/// What a reply says. Only one with a value of the contract is the coordinator's word.
fn answer(reply: Reply) -> Answer {
    let why = reply.reason.as_deref().map(line);
    let why = why.map(|why| why.trim_end_matches('.').to_owned());
    let value = reply.value.unwrap_or_default();
    let refused = reply.state == State::Refused;
    if schema::accepts("review-answer.v1", &value) {
        let why = why.clone().unwrap_or_else(|| "it gave no reason".into());
        match (refused, value["again"].as_bool(), value["id"].as_str()) {
            (true, Some(true), _) => return Answer::NotYet { why },
            (true, Some(false), _) => return Answer::Refused { why },
            (false, _, Some(id)) => {
                return Answer::Asked {
                    decision: id.into(),
                };
            }
            _ => {}
        }
    }
    let why = match refused {
        true => format!(
            "it does not serve the request, or took it too late ({})",
            why.unwrap_or_default()
        ),
        false => "its answer does not match its contract".into(),
    };
    Answer::None { why }
}

/// Write on the issue what its reviews found, and ask for the review where one is wanted.
pub async fn follow(hub: &dyn Hub, of: &Follow<'_>) -> Result<Followed> {
    let key = key(of.repo, of.pr)?;
    let row = async || {
        let row = read(hub, &key).await?;
        anyhow::Ok(row.context("the landing has no row")?.0)
    };
    let mut held = row().await?;
    let mut done = Followed {
        stands: String::new(),
        next: None,
        silent: false,
    };
    let Some(head) = held.head(&of.landing.commit, of.landing.second.as_ref()) else {
        return Ok(done);
    };
    if *of.revoked == Revoked::Unknown {
        done.stands = "It is not known which bridges are revoked, so no receipt counts and no \
                       review is asked for"
            .into();
        return Ok(done);
    }
    let now = hub.clock().now();
    let counted = held.counted(&head, of.revoked).into_iter();
    let found = counted.filter(|r| r.issue == of.issue);
    let found = found.filter_map(|r| Some((r.seq, r.words.clone()?)));
    let mut unwritten = None;
    for (seq, words) in found.collect::<Vec<_>>() {
        let of_words = format!("findings:{}:{}:{seq}", of.repo, of.issue);
        let written = issue::comment(hub, of.repo, of.issue, &of_words, &words, of.wait).await;
        let declined = match written {
            Ok(came) => came == Comment::Declined,
            Err(e) if e.is::<HubError>() => return Err(e),
            // Also a refusal can pass, as while the forge takes no write: they stay in the row
            // until the adaptor says what came of them.
            Err(e) => {
                let why = line(&format!("{e:#}"));
                tracing::warn!(repo = of.repo, issue = of.issue, %why, "its findings are not on it");
                unwritten.get_or_insert(why.trim_end_matches('.').to_owned());
                done.next = Some(now + of.every);
                match e.is::<Refused>() {
                    true => continue,
                    false => break,
                }
            }
        };
        if declined {
            tracing::warn!(
                repo = of.repo,
                issue = of.issue,
                seq,
                "the forge declined its findings"
            );
        }
        change(hub, key.clone(), |row| {
            let mut verdicts = row.verdicts.iter_mut();
            if let Some(receipt) = verdicts.find(|r| r.seq == seq) {
                (receipt.words, receipt.declined) = (None, declined);
            }
        })
        .await?;
        held = row().await?;
    }
    let landed = held.landed.as_ref();
    let landed = landed.filter(|l| l.commit == of.landing.commit);
    let base = landed.and_then(|l| l.base.as_deref()).or(of.before);
    let base = base.context("the landing has no commit before it")?;
    let came = Came::of(&held, &head, of.issue, of.revoked);
    match held.next(&came, &head, base, of, now) {
        Next::Send(request) if of.ask => {
            if held.request.as_ref() != Some(&request) {
                change(hub, key.clone(), |row| row.request = Some(request.clone())).await?;
            }
            let draft = request.draft(of.repo, of.pr);
            let answer = match ask::reply(hub, "coordinator", draft, of.wait).await {
                Ok(reply) => answer(reply),
                Err(e) if e.is::<HubError>() => return Err(e),
                Err(e) => {
                    done.silent = true;
                    let why = line(&format!("{e:#}"));
                    Answer::None { why }
                }
            };
            let again = matches!(answer, Answer::None { .. } | Answer::NotYet { .. });
            let at = hub.clock().now();
            if again {
                done.next = done.next.into_iter().chain([at + of.every]).min();
            }
            let tried = Tried {
                at: utc_stamp(at),
                answer,
            };
            change(hub, key.clone(), |row| {
                // The issue can have been closed meanwhile, and the request given up.
                let sent = row.request.as_mut().filter(|r| **r == request);
                if let Some(sent) = sent {
                    sent.tried = Some(tried);
                }
            })
            .await?;
            held = row().await?;
        }
        Next::Wait(until) => done.next = done.next.into_iter().chain([until]).min(),
        Next::Send(_) | Next::Rest => {}
    }
    let came = Came::of(&held, &head, of.issue, of.revoked);
    let counted = held.counted(&head, of.revoked);
    let written = written(&counted, of.issue, unwritten.as_deref());
    done.stands = held.stands(&came, &head, of.issue) + &written;
    Ok(done)
}
