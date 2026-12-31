//! All that stands against a model on an account: a sign-out, a hold, a limit,
//! the usage.
//! The picker refuses where there is any, and `doc.coordinator.accounts`
//! states the same (#3904), so no reader works the rules out a second time.
use crate::{
    Account, Cause, Pool, Refusal, allowance::SIGNED_OUT, cap::Counts, redact, rotation::reading,
};
use hgl_ai_kit::{
    Time,
    clock::{parse_stamp, utc_stamp},
};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The contract's bound of `detail`.
const DETAIL: usize = 200;

/// One thing that must end first.
#[derive(Clone, Debug)]
pub(crate) struct Against {
    refusal: Refusal,
    /// The earliest time at which it can end by itself, if that is known.
    until: Option<Time>,
    window: Window,
    detail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
struct Window {
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    window: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_at_pct: Option<f64>,
}

impl From<Refusal> for Against {
    fn from(refusal: Refusal) -> Self {
        Self {
            detail: Some(refusal.why.clone()),
            refusal,
            until: None,
            window: Window::default(),
        }
    }
}

impl Against {
    pub(crate) fn new(cause: Cause, why: impl Into<String>) -> Self {
        Refusal::new(cause, why).into()
    }

    /// The detail of a hold is its reason and nothing else.
    fn hold(hold: &Value) -> Self {
        Self {
            detail: hold["reason"].as_str().map(str::to_owned),
            ..Self::new(Cause::Hold, "dispatch hold").until(ends(hold))
        }
    }

    pub(crate) fn until(self, until: Option<Time>) -> Self {
        Self { until, ..self }
    }

    pub(crate) fn window(self, scope: &str, window: Option<&str>, stop: Option<f64>) -> Self {
        let named = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        let window = Window {
            scope: named(scope),
            window: window.and_then(named),
            stop_at_pct: stop,
        };
        Self { window, ..self }
    }

    /// When the window that is spent, or at the rules' stop, resets, if that is stated.
    pub(crate) fn resets(&self) -> Option<Time> {
        let window = matches!(self.refusal.cause, Some(Cause::Spent | Cause::Stop));
        self.until.filter(|_| window)
    }

    pub(crate) fn cause(&self) -> Option<Cause> {
        self.refusal.cause
    }

    /// When it can end by itself, if a time still to come is known.
    pub(crate) fn ends(&self, now: Time) -> Option<Time> {
        self.until.filter(|t| *t > now)
    }

    /// For a person, after the name of the account.
    pub(crate) fn told(&self) -> String {
        match self.refusal.cause {
            Some(Cause::Spent) => match (self.window.scope.as_deref(), &self.window.window) {
                (None | Some("all"), Some(window)) => format!("{window} is spent"),
                (Some(scope), Some(window)) => format!("{scope} {window} is spent"),
                (_, None) => "the vendor's limit is reached".into(),
            },
            Some(Cause::Hold) => match &self.detail {
                Some(why) => format!("held: {why}"),
                None => "held".into(),
            },
            Some(Cause::SignedOut) => "signed out".into(),
            _ => self.refusal.why.clone(),
        }
    }

    pub(crate) fn is_spent(&self) -> bool {
        self.refusal.cause == Some(Cause::Spent)
    }

    pub(crate) fn same_window(&self, other: &Self) -> bool {
        self.refusal.cause == other.refusal.cause && self.window == other.window
    }

    /// The same window by another source: a reset that one of them knows
    /// counts, and the later of two.
    pub(crate) fn extend(&mut self, other: &Self) {
        self.until = self.until.max(other.until);
    }

    /// The order in which causes end: a place comes free, then by the known
    /// end, then what has none. A time that has passed counts as now.
    pub(crate) fn rank(&self, now: Time) -> (u8, Option<Time>, Option<Cause>) {
        let cause = self.refusal.cause;
        match self.until {
            _ if cause == Some(Cause::Full) => (0, None, cause),
            Some(until) => (1, Some(until.max(now)), cause),
            None => (2, None, cause),
        }
    }
}

/// A host whose bridge gave no answer to a bind takes no new task. Nothing
/// says when it will, and the rules have no hold on it.
pub(crate) fn no_answer(host: &str) -> Refusal {
    Refusal::new(Cause::Hold, format!("the bridge of {host} does not answer"))
}

fn ends(hold: &Value) -> Option<Time> {
    hold["until"].as_str().and_then(parse_stamp)
}

/// What stands against one model on one account.
pub(crate) struct Standing {
    signed_out: Option<Against>,
    holds: Vec<Against>,
    limits: Vec<Against>,
    usage: Vec<Against>,
    /// For the order of accounts that pass.
    pub used: f64,
}

impl Standing {
    pub(crate) fn all(self) -> impl Iterator<Item = Against> {
        let holds = self.signed_out.into_iter().chain(self.holds);
        holds.chain(self.limits).chain(self.usage)
    }

    pub(crate) fn is_signed_out(&self) -> bool {
        self.signed_out.is_some()
    }

    /// As the picker words them: one hold and one word of the usage are enough.
    pub(crate) fn refusals(&self) -> Vec<Refusal> {
        let first = |all: &[Against]| all.first().map(|a| a.refusal.clone());
        let limits = self.limits.iter().map(|a| a.refusal.clone());
        let signed_out = self.signed_out.iter().map(|a| a.refusal.clone());
        signed_out
            .chain(first(&self.holds))
            .chain(limits)
            .chain(first(&self.usage))
            .collect()
    }
}

/// Why an account or a model gets no work now.
#[derive(Clone, Debug, PartialEq, Serialize)]
struct Stated {
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<Cause>,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(flatten)]
    window: Window,
}

impl Stated {
    fn new(against: &Against, now: Time) -> Self {
        let detail = against.detail.clone().filter(|d| !d.is_empty());
        Self {
            cause: against.refusal.cause,
            until: against.until.filter(|t| *t > now).map(utc_stamp),
            detail: detail.map(|d| redact::bound(d, DETAIL)),
            window: against.window.clone(),
        }
    }
}

/// An account of `doc.coordinator.accounts`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccountState {
    host: String,
    runtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<String>,
    open: bool,
    #[serde(flatten)]
    stated: Option<Stated>,
    workers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    models: BTreeMap<String, ModelState>,
}

/// A model that the mix offers on it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ModelState {
    open: bool,
    #[serde(flatten)]
    stated: Option<Stated>,
    workers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stops: Vec<Window>,
}

impl Pool<'_> {
    /// All that stands against this model on this account, with these holds.
    /// `own` are the places that no end of another task frees: those of the
    /// control seats, and for a pick those of its own task.
    pub(crate) fn standing(
        &self,
        holds: &[&Value],
        login: &str,
        account: &Account,
        model: &str,
        counts: &Counts,
        own: &Counts,
    ) -> Standing {
        let mut limits = Vec::new();
        if let Some(limit) = account.workers
            && counts.account(login) >= limit
        {
            let places = limit.saturating_sub(own.account(login));
            let why = format!(
                "account limit: {} of {limit} workers",
                counts.account(login)
            );
            limits.push(Refusal::limit(places, why).into());
        }
        if let Some(limit) = account.models.get(model).map(|l| l.workers)
            && counts.model(login, model) >= limit
        {
            let places = limit.saturating_sub(own.model(login, model));
            let taken = counts.model(login, model);
            let why = format!("model limit for {model}: {taken} of {limit} workers");
            limits.push(Refusal::limit(places, why).into());
        }
        let (used, usage) = match self
            .rules
            .against(login, account, model, self.usage, self.now)
        {
            Ok(used) => (used, Vec::new()),
            Err(against) => (f64::INFINITY, against),
        };
        let signed_out = account.signed_out(login, self.signed_out);
        Standing {
            signed_out: signed_out.then(|| Against::new(Cause::SignedOut, SIGNED_OUT)),
            holds: holds.iter().map(|hold| Against::hold(hold)).collect(),
            limits,
            usage,
            used,
        }
    }

    /// Whether each account of the rules gets work now, and if not why.
    pub fn accounts(&self) -> BTreeMap<String, AccountState> {
        // By account and model, the roles that the mix offers it for.
        let mut offers: BTreeMap<&str, BTreeMap<&str, BTreeSet<&str>>> = BTreeMap::new();
        for row in &self.rules.mix {
            for offer in &row.models {
                for login in &offer.accounts {
                    let models = offers.entry(login).or_default();
                    models.entry(&offer.model).or_default().insert(&row.role);
                }
            }
        }
        let counts = self.counts(None, &BTreeSet::new());
        let seats = self.seats();
        let state = |(login, account): (&String, &Account)| {
            let mut models = BTreeMap::new();
            let mut closed = Vec::new();
            let policy = &self.rules.usage_dispatch;
            for (model, roles) in offers.remove(login.as_str()).unwrap_or_default() {
                let last = self.last_against(login, account, (model, &roles), &counts, &seats);
                let stops = policy.stops(login, &account.runtime, model).into_iter();
                let stops = stops.map(|((scope, window), stop)| Window {
                    scope: Some(scope.to_owned()),
                    window: Some(window.to_owned()),
                    stop_at_pct: Some(stop),
                });
                let state = ModelState {
                    open: last.is_none(),
                    stated: last.as_ref().map(|a| Stated::new(a, self.now)),
                    workers: counts.model(login, model),
                    limit: account.models.get(model).map(|l| l.workers),
                    stops: stops.collect(),
                };
                models.insert(model.to_owned(), state);
                closed.extend(last);
            }
            if models.is_empty() {
                closed.push(Against::new(Cause::Off, "no row of the mix offers it"));
            }
            let open = models.values().any(|m| m.open);
            // One model is enough, so the one that works again first counts.
            let first = closed.iter().min_by_key(|a| a.rank(self.now));
            let first = first.filter(|_| !open);
            let read = reading(login, account, policy, self.usage);
            let state = AccountState {
                host: account.host.clone(),
                runtime: account.runtime.clone(),
                usage: read.map(|r| format!("{}.{}", r.runtime, r.account)),
                open,
                stated: first.map(|a| Stated::new(a, self.now)),
                workers: counts.account(login),
                limit: account.workers,
                models,
            };
            (login.clone(), state)
        };
        self.rules.accounts.iter().map(state).collect()
    }

    /// Of all that stands against the model, what ends last. A hold counts
    /// only if each role has one, and then those of the role that is free
    /// first.
    fn last_against(
        &self,
        login: &str,
        account: &Account,
        (model, roles): (&str, &BTreeSet<&str>),
        counts: &Counts,
        seats: &Counts,
    ) -> Option<Against> {
        let holds = &self.rules.dispatch_hold;
        let holds = roles
            .iter()
            .map(|role| {
                let over = holds.over(role, None, &account.host, Some(login));
                over.collect::<Vec<_>>()
            })
            .min_by_key(|over| over.iter().map(|h| Against::hold(h).rank(self.now)).max())
            .unwrap_or_default();
        let standing = self.standing(&holds, login, account, model, counts, seats);
        // The picker takes no model without a family, whoever asks.
        let family = self.rules.family(model).err();
        let family = family.map(|refusal| Against::new(Cause::Off, refusal.why));
        let silent = self.snapshot.silent.contains(&account.host);
        let silent = silent.then(|| Against::from(no_answer(&account.host)));
        let Standing {
            signed_out,
            holds,
            limits,
            usage,
            ..
        } = standing;
        let all = silent
            .into_iter()
            .chain(signed_out)
            .chain(holds)
            .chain(limits)
            .chain(usage)
            .chain(family);
        all.max_by_key(|a| a.rank(self.now))
    }

    /// When `accounts` can next change with no event.
    pub(crate) fn next_turn(&self) -> Option<Time> {
        let holds = self.rules.dispatch_hold.holds.iter().filter_map(ends);
        let turns = self.rules.usage_dispatch.turns(self.usage);
        holds.chain(turns).filter(|t| *t > self.now).min()
    }
}
