//! A local gate can lend its verified source to other units. Tree sees one user
//! throughout. The first build keeps its durable claim even if it finishes first.
use super::*;
use std::{
    collections::BTreeSet,
    sync::{Mutex, Weak},
};

#[derive(PartialEq, Eq)]
pub(crate) struct Gate {
    repo: String,
    issue: u64,
    head: String,
    base: String,
    life: Value,
}

impl Gate {
    pub(crate) fn of(r: &Value) -> Option<Self> {
        let body = request::asked_body(&r["asked"]);
        if r["purpose"] != "gate" || !body["tree"].is_null() {
            return None;
        }
        Some(Self {
            repo: r["repo"].as_str()?.into(),
            issue: task_issue(r)?,
            head: r["head"].as_str()?.into(),
            base: r["base"].as_str()?.into(),
            life: body["life"].clone(),
        })
    }
}

pub(super) fn cold(r: &Value) -> bool {
    let body = request::asked_body(&r["asked"]);
    body["cold"] == true || body["measurement"] == true || r["replaces"].is_string()
}

struct Checkout {
    owner: String,
    users: BTreeSet<String>,
    dir: String,
    // Withdraw the offer before tree free, including when its reply is lost.
    offer: Option<Arc<Gate>>,
}

#[derive(Default)]
pub(super) struct Gates(Mutex<BTreeMap<String, Checkout>>);

pub(super) enum Release {
    Done(bool),
    Last(String),
}

impl Gates {
    pub(super) fn key(&self, id: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|(_, c)| c.owner == id || c.users.contains(id))
            .map(|(key, _)| key.clone())
    }

    /// Called under the per-checkout release lock, after this build's writers
    /// and cleanup have settled. Keep the last user until tree acknowledges.
    pub(super) fn leave(&self, key: &str, id: &str) -> Release {
        let mut gates = self.0.lock().unwrap();
        let Some(c) = gates.get_mut(key) else {
            return Release::Last(id.into());
        };
        if !c.users.contains(id) {
            return Release::Done(true);
        }
        if c.users.len() > 1 {
            c.users.remove(id);
            return Release::Done(id != c.owner);
        }
        c.offer = None;
        Release::Last(c.owner.clone())
    }

    pub(super) fn released(&self, key: &str, owner: &str) {
        let mut gates = self.0.lock().unwrap();
        if gates.get(key).is_some_and(|c| c.owner == owner) {
            gates.remove(key);
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the gate returned its checkout before this reader arrived")]
pub(crate) struct Returned;

impl Lane {
    /// Tree still names this build, but every remaining reader now has its own
    /// queue reservation. The first build need no longer block the next user.
    pub(crate) fn lent(&self, id: &str) -> bool {
        self.gates
            .0
            .lock()
            .unwrap()
            .values()
            .any(|c| c.owner == id && !c.users.contains(id))
    }

    /// Only the local executor confines each step to read-only source and its
    /// own writable roots. A follower may yield its place before becoming a lead.
    pub(crate) fn share_gate(&self, r: &Value, job: &Prepared) -> Option<Weak<Gate>> {
        if self.cfg.remote.is_some() {
            return None;
        }
        let gate = Arc::new(Gate::of(r)?);
        let mut gates = self.gates.0.lock().unwrap();
        let c = gates.entry(job.tree_key.clone()).or_insert(Checkout {
            owner: job.meta.id.clone(),
            users: BTreeSet::from([job.meta.id.clone()]),
            dir: job.ws.job.clone()?,
            offer: Some(gate),
        });
        c.offer.as_ref().map(Arc::downgrade)
    }

    pub(super) fn read_gate(
        &self,
        r: &Value,
    ) -> Result<(Workspace, String, SlotUse, Option<String>)> {
        let id = field(r, "id")?;
        let gate = Gate::of(r).context("missing gate input")?;
        // Register before any fallible I/O. A lost race with the last release
        // goes back through the queue, never through a second tree make.
        let (key, dir) = {
            let mut gates = self.gates.0.lock().unwrap();
            let (key, c) = gates
                .iter_mut()
                .find(|(_, c)| c.offer.as_deref() == Some(&gate))
                .ok_or(Returned)?;
            ensure!(c.users.insert(id.into()), "already reading gate checkout");
            (key.clone(), c.dir.clone())
        };
        self.taking.lock().unwrap().insert(id.into());
        let tmp = format!("{dir}/tmp/{id}");
        // The warm build can write *all* of dir/build, including cold slots.
        let ws = Workspace {
            src: format!("{dir}/src"),
            build: format!("{tmp}/build"),
            tmp,
            job: Some(dir),
            clone: None,
            slot: true,
            base_sha: Some(gate.base),
        };
        self.workspaces
            .lock()
            .unwrap()
            .insert(id.into(), ws.clone());
        self.prepare_tree(&ws.build, &ws.tmp)?;
        let reason = (!cold(r)).then(|| "private output for a shared gate checkout".into());
        Ok((ws, key, SlotUse::Cold, reason))
    }
}
