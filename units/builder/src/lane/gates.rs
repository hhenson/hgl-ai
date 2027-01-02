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

/// Whether the build `r` compiles into a directory of its own.
pub(crate) fn cold(r: &Value) -> bool {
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

/// Only Kept still needs this build's queue reservation. A lent checkout
/// retains the owner's durable claim until the last reader returns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Freed,
    Lent,
    Kept,
}

pub(super) enum Release {
    Done(Outcome),
    Last(String),
}

impl Gates {
    pub(super) fn withdraw(&self, key: &str) {
        if let Some(c) = self.0.lock().unwrap().get_mut(key) {
            c.offer = None;
        }
    }

    pub(super) fn entry(&self, id: &str) -> Option<(String, String)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|(_, c)| c.owner == id || c.users.contains(id))
            .map(|(key, c)| (key.clone(), c.dir.clone()))
    }

    pub(super) fn dir(&self, key: &str) -> Option<String> {
        self.0.lock().unwrap().get(key).map(|c| c.dir.clone())
    }

    /// Called under the per-checkout release lock, after this build's writers
    /// and cleanup have settled. Keep the last user until tree acknowledges.
    pub(super) fn leave(&self, key: &str, id: &str) -> Release {
        let mut gates = self.0.lock().unwrap();
        let Some(c) = gates.get_mut(key) else {
            return Release::Last(id.into());
        };
        if !c.users.contains(id) {
            return Release::Done(Outcome::Freed);
        }
        if c.users.len() > 1 {
            c.users.remove(id);
            return Release::Done(if id == c.owner {
                Outcome::Lent
            } else {
                Outcome::Freed
            });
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
#[error("the gate withdrew its checkout before this reader arrived")]
pub(crate) struct Returned;

impl Lane {
    #[cfg(test)]
    pub(crate) fn lends(&self) -> bool {
        let gates = self.gates.0.lock().unwrap();
        gates.values().any(|c| c.offer.is_some())
    }

    /// Either the reader's release or the owner's result can finish first.
    pub(crate) fn returned_owner(&self, id: &str) -> Option<String> {
        self.returned
            .lock()
            .unwrap()
            .iter()
            .find(|(owner, reader)| *owner == id || *reader == id)
            .map(|(owner, _)| owner.clone())
    }

    pub(crate) fn retired(&self, owner: &str) {
        self.returned.lock().unwrap().remove(owner);
    }

    /// Tree still names this build, but every remaining reader now has its own
    /// queue reservation. The first build need no longer block the next user.
    pub(super) fn lent(&self, id: &str) -> bool {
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
        crate::build::check_build_id(id)?;
        let gate = Gate::of(r).context("missing gate input")?;
        // A queue grant can predate a failed settle or the last release.
        // Serialize the proof and registration with both, without holding
        // the gates map across a wait or an executor call.
        let (key, dir) = self
            .gates
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|(_, c)| c.offer.as_deref() == Some(&gate))
            .map(|(key, c)| (key.clone(), c.dir.clone()))
            .ok_or(Returned)?;
        {
            let turn = self.releases.turn(&key);
            let _one = turn.wait(|| ());
            if !self.settled_for_use(&key, id, Some(&dir)) {
                return Err(Returned.into());
            }
            let mut gates = self.gates.0.lock().unwrap();
            let c = gates
                .get_mut(&key)
                .filter(|c| c.offer.as_deref() == Some(&gate) && c.dir == dir)
                .ok_or(Returned)?;
            ensure!(c.users.insert(id.into()), "already reading gate checkout");
        }
        self.taking.lock().unwrap().insert(id.into());
        // Tree lists only the owner. Record the key before creating anything
        // in the checkout so a fresh worker can find this reader's scratch.
        self.install(&self.cfg.root.join("gate-readers"), id, key.as_bytes())?;
        // The warm build can write *all* of dir/build, including cold slots.
        let build = format!("{dir}/tmp/{id}/build");
        let ws = self.tree_workspace(&dir, id, build, Some(gate.base))?;
        let reason = (!cold(r)).then(|| "private output for a shared gate checkout".into());
        Ok((ws, key, SlotUse::Cold, reason))
    }

    pub(super) fn forget_reader(&self, id: &str) -> Result<()> {
        crate::build::check_build_id(id)?;
        match fs::remove_file(self.cfg.root.join("gate-readers").join(id)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            removed => Ok(removed?),
        }
    }

    /// A restart loses the in-memory users. Tree still names only the owner.
    /// Check under the same release lock as recovery, before returning the key.
    pub(super) fn has_readers(&self, key: &str) -> Result<bool> {
        if self.cfg.remote.is_some() {
            return Ok(false);
        }
        let entries = match fs::read_dir(self.cfg.root.join("gate-readers")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            read => read?,
        };
        for entry in entries {
            let entry = entry?;
            // Ignore the temporary files of an atomic install.
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|id| crate::build::check_build_id(id).is_ok())
            {
                continue;
            }
            match fs::read_to_string(entry.path()) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                read => {
                    if read? == key {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// After restart get the current path from tree. Never return somebody
    /// else's tree or follow a link left in scratch by a build.
    pub(super) fn recover_reader(&self, id: &str, rows: &[Value]) -> Result<Outcome> {
        if self.cfg.remote.is_some() || crate::build::check_build_id(id).is_err() {
            return Ok(Outcome::Freed);
        }
        let key = match fs::read_to_string(self.cfg.root.join("gate-readers").join(id)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Outcome::Freed),
            read => read?,
        };
        let turn = self.releases.turn(&key);
        let _one = turn.wait(|| ());
        if let Some(row) = rows
            .iter()
            .find(|r| r["host"] == self.cfg.host && r["key"] == key)
        {
            let dir = self.checkout_path(&json!({"dir":row["path"]}))?;
            if !self.settled_for_use(&key, id, Some(&dir)) {
                return Ok(Outcome::Kept);
            }
            match crate::cache::at::open_pinned(&Path::new(&dir).join("tmp")) {
                Ok(tmp) => {
                    let name = std::ffi::CString::new(id)?;
                    removed(&tmp, &name, crate::cache::remove_at(&tmp, &name))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.forget_reader(id)?;
        Ok(Outcome::Freed)
    }
}

/// NOENT can refer to a child that disappeared during the walk.
fn removed(
    tmp: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
    result: rustix::io::Result<()>,
) -> Result<()> {
    use rustix::{
        fs::{AtFlags, statat},
        io::Errno,
    };
    match result {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    match statat(tmp, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => bail!("gate reader scratch still present"),
    }
}

#[test]
fn missing_child_does_not_prove_reader_scratch_is_gone() {
    let root = tempfile::tempdir().unwrap();
    let tmp = fs::File::open(root.path()).unwrap();
    let reader = root.path().join("reader");
    fs::create_dir(&reader).unwrap();
    let missing = Err(rustix::io::Errno::NOENT);
    assert!(removed(&tmp, c"reader", missing).is_err());
    fs::remove_dir(reader).unwrap();
    removed(&tmp, c"reader", missing).unwrap();
}
