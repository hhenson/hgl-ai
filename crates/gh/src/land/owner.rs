//! Only the console may publish on this owner subject. The ordinary operator
//! queue never sees a registration or an execution request as a Land ask.
use super::{Bus, Forge, Guard, Note, NoteKind, Result, Seat, Settings, forge, queue::LandAsk};
use crate::{gate::policy, invalid};
use hgl_ai_build_client::store;
use hgl_ai_proto::{
    Family,
    build::{Platform, VerdictWord, check_build_id, verdict_key, verdict_platform},
    check_head,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn recipient() -> Seat {
    Seat::new("lander").expect("lander address")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub main: String,
    pub tree: String,
    /// Actual task issue and contributor attested by the owner.
    pub task: u64,
    pub author: Seat,
    pub family: Family,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    pub target: Target,
    route: String,
    by: String,
    stream: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Register,
    Request(u64),
    Withdraw(u64),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    registration: Registration,
    action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Authority {
    pub registration: u64,
    pub work: Registration,
}

impl Registration {
    fn valid(&self, s: &Settings, stream: &str) -> bool {
        let t = &self.target;
        self.stream == stream
            && s.repos.contains(&t.repo)
            && !s.github_serves(&t.repo)
            && self.route == s.resolved_repo(&t.repo).landing_route()
            && t.pr > 0
            && t.task > 0
            && t.task != t.pr
            && [&t.head, &t.main, &t.tree]
                .into_iter()
                .all(|id| check_head(id).is_ok())
            && (!t.author.is_reserved() || t.author.is_owner())
            && t.family.as_str() != "unknown"
            && !self.by.is_empty()
    }

    pub(super) async fn matches(
        &self,
        forge: &impl Forge,
        s: &Settings,
        pull: &forge::LandPull,
    ) -> Result<bool> {
        let t = &self.target;
        if pull.number != t.pr
            || pull.head != t.head
            || pull.state != "open"
            || pull.merged
            || pull.draft
            || pull.base != "main"
            || !pull
                .author
                .as_ref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&s.owner))
            || !pull
                .head_repo
                .as_ref()
                .is_some_and(|r| r.eq_ignore_ascii_case(&s.full(&t.repo)))
        {
            return Ok(false);
        }
        let issue = forge::IssueRef::new(s.full(&t.repo), t.task);
        Ok(forge
            .tier_issue(&issue)
            .await?
            .is_some_and(|i| policy::bound_task(&issue, &i)))
    }
}

struct Entry {
    authority: Authority,
    request: Option<LandAsk>,
}

/// Rebuild from retained protected messages only. A new registration
/// supersedes an old one. Expiry of either half, withdrawal or a new stream
/// invalidates the pair. Repeating a request cannot acquire a new identity.
async fn entries(bus: &Bus, s: &Settings, stream: &str, through: u64) -> Result<Vec<Entry>> {
    let mut entries = BTreeMap::<_, Entry>::new();
    let subject = recipient().owner_subject();
    let mut from = 1;
    while from <= through {
        let (page, last) = bus
            .read_subjects_page(vec![subject.clone()], from, 256, None)
            .await?;
        for item in page {
            let n = item.note;
            if item.seq > through
                || item.subject != subject
                || !n.sender.is_owner()
                || n.kind != NoteKind::Note
                || n.recipient != recipient()
            {
                continue;
            }
            let Ok(Command {
                registration: work,
                action,
            }) = serde_json::from_str(&n.body)
            else {
                continue;
            };
            let t = &work.target;
            if !work.valid(s, stream)
                || n.by.as_ref() != Some(&work.by)
                || n.repo.as_ref() != Some(&t.repo)
                || n.issue != t.pr
                || n.head.as_ref() != Some(&t.head)
            {
                continue;
            }
            let key = (t.repo.clone(), t.pr);
            match action {
                Action::Register => {
                    entries.insert(
                        key,
                        Entry {
                            authority: Authority {
                                registration: item.seq,
                                work,
                            },
                            request: None,
                        },
                    );
                }
                Action::Request(seq) | Action::Withdraw(seq) => {
                    let Some(entry) = entries
                        .get_mut(&key)
                        .filter(|e| e.authority.registration == seq && e.authority.work == work)
                    else {
                        continue;
                    };
                    if action == Action::Withdraw(seq) {
                        entries.remove(&key);
                    } else if entry.request.is_none() {
                        entry.request = Some(LandAsk {
                            stream: stream.into(),
                            seq: item.seq,
                            repo: t.repo.clone(),
                            pr: t.pr,
                            head: t.head.clone(),
                            asked_at: n.created_at,
                            body: n.body,
                            owner: Some(Box::new(entry.authority.clone())),
                        });
                    }
                }
            }
        }
        let Some(last) = last else { break };
        from = last + 1;
    }
    if bus.notes_tail().await?.0 != stream {
        return Err(invalid("owner request stream changed"));
    }
    Ok(entries.into_values().collect())
}

/// Publish only. No Forge or landing credential crosses into the console.
pub async fn publish(
    bus: &Bus,
    s: &Settings,
    by: String,
    target: Target,
    action: Action,
) -> Result<u64> {
    if !bus.uses_nkey() || bus.credential_role() != Some("console") {
        return Err(invalid("owner landing requires the console hub credential"));
    }
    let (stream, through) = bus.notes_tail().await?;
    let registration = Registration {
        route: s.resolved_repo(&target.repo).landing_route(),
        target,
        by,
        stream: stream.clone(),
    };
    if !registration.valid(s, &stream)
        || (!matches!(action, Action::Withdraw(_))
            && !s
                .lander_repos()?
                .contains(&registration.target.repo.as_str()))
    {
        return Err(invalid("invalid owner landing or repository not served"));
    }
    if let Action::Request(seq) | Action::Withdraw(seq) = action
        && !entries(bus, s, &stream, through).await?.iter().any(|e| {
            e.authority.registration == seq
                && e.authority.work == registration
                && (e.request.is_none() || action == Action::Withdraw(seq))
        })
    {
        return Err(invalid("no matching open owner registration"));
    }
    let cmd = Command {
        registration,
        action,
    };
    let mut n = Note::new(
        Seat::owner(),
        recipient(),
        NoteKind::Note,
        serde_json::to_string(&cmd).expect("owner command encodes"),
    );
    n.by = Some(cmd.registration.by);
    let t = cmd.registration.target;
    n.repo = Some(t.repo);
    n.issue = t.pr;
    n.head = Some(t.head);
    let id = publication_id(&n, action);
    Ok(bus.send_with_id(&n, &id).await?.seq)
}

fn publication_id(note: &Note, action: Action) -> String {
    // Two registrations of identical work are different owner decisions,
    // even within one Note timestamp. Requests and withdrawals name their
    // registration and keep the normal content-based deduplication.
    match action {
        Action::Register => format!("owner-register/{}", hgl_ai_bus::holder::random_id()),
        _ => note.msg_id(),
    }
}

pub(super) async fn requests(
    bus: &Bus,
    s: &Settings,
    stream: &str,
    through: u64,
) -> Result<Vec<LandAsk>> {
    Ok(entries(bus, s, stream, through)
        .await?
        .into_iter()
        .filter_map(|e| e.request)
        .collect())
}

pub(crate) async fn registrations(s: &Settings, bus: &Bus, through: u64) -> Result<Vec<Authority>> {
    if !s.repos.iter().any(|repo| super::service::serves(s, repo)) {
        return Ok(Vec::new());
    }
    let stream = bus.notes_tail().await?.0;
    Ok(entries(bus, s, &stream, through)
        .await?
        .into_iter()
        .map(|e| e.authority)
        .filter(|a| super::service::serves(s, &a.work.target.repo))
        .collect())
}

impl Authority {
    /// The coordinator's cutoff is only for discovery. A replacement can
    /// name identical work, so compare the sequence and stream as well.
    pub(crate) async fn active(&self, s: &Settings, bus: &Bus) -> Result<bool> {
        let (stream, last) = bus.notes_tail().await?;
        if stream != self.work.stream {
            return Ok(false);
        }
        let current = entries(bus, s, &stream, last).await?;
        let (now, first, through) = bus.notes_window().await?;
        Ok(now == stream
            && through == last
            && first <= self.registration
            && current.iter().any(|e| &e.authority == self))
    }
}

impl Registration {
    pub(crate) async fn verified(
        &self,
        adapter: &impl Forge,
        s: &Settings,
        bus: &Bus,
    ) -> Result<bool> {
        let t = &self.target;
        let forge = forge::Guarded::new(adapter, Guard::new(Some(bus), None));
        let pull = match forge.land_pull(&t.repo, t.pr).await {
            Ok(p) => p,
            Err(e) if super::queue::missing(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(Box::pin(self.matches(&forge, s, &pull)).await?
            && forge.main_head(&t.repo).await? == t.main
            && Box::pin(
                crate::builds::LandingTrees::for_repo(s, &t.repo, forge.git_read_token())
                    .of(&t.head, &t.main),
            )
            .await
            .as_ref()
                == Some(&t.tree))
    }
}

impl Target {
    /// Require the protected builder bucket on both platforms, even for
    /// path skips and equivalent projected trees.
    pub(super) async fn protected(&self, bus: &Bus, s: &Settings) -> Result<bool> {
        let rules = s.gate_rules(&self.repo);
        let Some(recipe) = store::recipe_get(bus, &self.repo, None)
            .await
            .map_err(crate::store_err)?
        else {
            return Ok(false);
        };
        for platform in [Platform::Linux, Platform::Macos] {
            let Some(name) = rules
                .verdicts
                .iter()
                .find(|n| verdict_platform(n) == Some(platform))
            else {
                return Ok(false);
            };
            let key = verdict_key(
                &self.repo,
                self.pr,
                name,
                &self.head,
                &self.main,
                recipe.revision,
            );
            let Some(row) = bus.verdict_get(&key).await? else {
                return Ok(false);
            };
            let pass = store::effective_verdict(bus, &row.value)
                .await
                .map_err(crate::store_err)?;
            if !pass.is_some_and(|v| {
                v.is_for(&self.head, &self.main)
                    && v.word == VerdictWord::Pass
                    && v.recipe == Some(recipe.revision)
                    && v.tree.as_ref() == Some(&self.tree)
                    && v.id.as_deref().is_some_and(|id| check_build_id(id).is_ok())
                    && v.builder.is_some()
            }) {
                return Ok(false);
            }
        }
        Ok(store::recipe_get(bus, &self.repo, None)
            .await
            .map_err(crate::store_err)?
            .is_some_and(|r| r.revision == recipe.revision))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_registrations_in_one_second_have_distinct_publication_ids() {
        let mut note = Note::new(Seat::owner(), recipient(), NoteKind::Note, "same target");
        note.created_at = "20261216T000000Z".into();
        let id = |action| publication_id(&note, action);
        assert_ne!(id(Action::Register), id(Action::Register));
        for action in [Action::Request(7), Action::Withdraw(7)] {
            assert_eq!(id(action), note.msg_id());
        }
    }
}
