use super::*;

impl Lane {
    pub fn tree(&self, cmd: &str, args: &[&str], input: Option<Value>) -> Result<Value> {
        let (exit, result) = self.tree_command(cmd, args, input)?;
        if exit == Some(1) && result["code"] == "merge-conflict" {
            return Err(ready::Refused(format!("tree {cmd}: {}", field(&result, "error")?)).into());
        }
        if exit == Some(1) && cmd == "remove" {
            return Err(RemovalRefused(field(&result, "error")?.into()).into());
        }
        ensure!(exit == Some(0), "tree {cmd}: {}", field(&result, "error")?);
        Ok(result)
    }

    /// Tree's list, without the sizes: their walk of every checkout takes minutes on a host
    /// with many, and nothing here reads them (hgl-ai#6569).
    pub(crate) fn listed(&self) -> Result<Value> {
        self.tree("list", &[NO_SIZE], None)
    }

    /// Keep every other make, copy and removal of this process off the task of `place` until
    /// this goes. Those of other tasks go on.
    pub(crate) fn fence(&self, place: &str) -> Fence {
        let task = task_of(place);
        let mut fenced = self.fences.held.lock().unwrap();
        while !fenced.insert(task.clone()) {
            let _idle = crate::service::suspend_budget();
            fenced = self.fences.released.wait(fenced).unwrap();
        }
        Fence {
            fences: self.fences.clone(),
            task,
        }
    }

    /// Whether [`Self::fence`] would wait.
    #[cfg(test)]
    pub(crate) fn is_fenced(&self, place: &str) -> bool {
        self.fences.held.lock().unwrap().contains(&task_of(place))
    }

    /// Remove `place` in the opening `opening`, at the end known by `id`. Tree judges both
    /// under its lock, so this can run again at any time. `holds` tells whether the opening
    /// still means what it did: it is asked after every wait, and no build here is given the
    /// place between its answer and tree's.
    pub(crate) fn remove_opening(
        &self,
        place: &str,
        opening: &str,
        id: &str,
        holds: impl FnOnce() -> Result<bool>,
    ) -> Result<Removal> {
        self.settle_place(place)?;
        let _fence = self.fence(place);
        if !holds()? {
            return Ok(Removal::Void);
        }
        let args = [place, "--opening", opening, "--id", id];
        let (exit, result) = self.tree_command("remove", &args, None)?;
        let code = result["code"].as_str().filter(|_| exit == Some(1));
        match (exit, code) {
            // Another service can have removed it already.
            (Some(0), _) | (_, Some("gone")) => Ok(Removal::Gone),
            (_, Some("other-opening")) => {
                tracing::info!(%place, %opening, "another opening has the place");
                Ok(Removal::Other)
            }
            (_, Some("not-on-forge")) => Err(NotOnForge(field(&result, "error")?.into()).into()),
            _ => bail!("{}", field(&result, "error")?),
        }
    }

    /// The opening of its task's place that the build `id` was given here, once.
    pub(crate) fn opening_of(&self, id: &str) -> Option<String> {
        self.openings.lock().unwrap().remove(id)
    }

    /// Give the tree back. Retry while a writer or another reader still needs it.
    pub fn free(&self, key: &str, id: &str) -> Result<bool> {
        Ok(self.release(key, id)? == Outcome::Freed)
    }

    pub(crate) fn release(&self, key: &str, id: &str) -> Result<Outcome> {
        self.free_at(key, id, None, || ())
    }

    /// [`Lane::free`], which calls `waits` once it finds another release of `key` under way
    /// (tests).
    #[doc(hidden)]
    pub fn free_told(&self, key: &str, id: &str, waits: impl FnOnce()) -> Result<bool> {
        Ok(self.free_at(key, id, None, waits)? == Outcome::Freed)
    }

    // Called under the release lock. On either side of cleanup and before
    // joining, a failed proof invalidates every outstanding reader grant.
    pub(super) fn settled_for_use(&self, key: &str, id: &str, dir: Option<&str>) -> bool {
        self.exec
            .settle_for(dir, Some(key))
            .inspect_err(|error| {
                self.gates.withdraw(key);
                tracing::warn!(%id, %key, ?error, "keeping a checkout that a command may still write");
            })
            .is_ok()
    }

    // Without a workspace the build failed while it took the tree, or before a restart.
    // If `dir` is not known either, `settle_for` scopes the fallback by `key`.
    pub(super) fn free_at(
        &self,
        key: &str,
        id: &str,
        dir: Option<String>,
        waits: impl FnOnce(),
    ) -> Result<Outcome> {
        // One at a time from the cleanup to the release. Else a second call for the same
        // build could still clean when the next build has the checkout.
        let turn = self.releases.turn(key);
        let _one = turn.wait(waits);
        // A sweep of the owner can have queued behind its last reader.
        if self.returned.lock().unwrap().contains_key(id) {
            return Ok(Outcome::Freed);
        }
        // Only tree's user can return a shared checkout, once the last reader leaves.
        if self.lent(id) {
            return Ok(Outcome::Lent);
        }
        let workspace = self.workspaces.lock().unwrap().get(id).cloned();
        let dir = workspace
            .as_ref()
            .and_then(|ws| ws.job.clone())
            .or(dir)
            .or_else(|| self.gates.dir(key));
        let settled = || self.settled_for_use(key, id, dir.as_deref());
        if !settled() {
            return Ok(Outcome::Kept);
        }
        let cleanup = workspace
            .as_ref()
            .map(|ws| self.exec.cleanup(ws))
            .transpose();
        // The cleanup's own commands count too.
        if !settled() {
            return Ok(Outcome::Kept);
        }
        if workspace
            .as_ref()
            .is_some_and(|ws| Path::new(&ws.build).starts_with(&ws.tmp))
        {
            cleanup
                .as_ref()
                .map_err(|e| anyhow::anyhow!("cleaning gate reader: {e:?}"))?;
            self.forget_reader(id)?;
        }
        self.workspaces.lock().unwrap().remove(id);
        let owner = match self.gates.leave(key, id) {
            gates::Release::Done(freed) => {
                if freed == Outcome::Freed {
                    self.taking.lock().unwrap().remove(id);
                }
                cleanup.map_err(|e| anyhow::anyhow!("cleaning workspace: {e:?}"))?;
                return Ok(freed);
            }
            gates::Release::Last(owner) => owner,
        };
        if self.has_readers(key)? {
            return Ok(Outcome::Lent);
        }
        let (exit, result) = self.tree_command(
            "free",
            &[],
            Some(json!({"key":key,"user":{"kind":"build","build":owner}})),
        )?;
        // On replay another user may have taken the tree already.
        // Our build owes no further release in that case.
        if exit == Some(1) && result["code"] == "in-use" {
            // Without that user named, such as while another command has the place's lock,
            // our claim can still stand.
            if !other_user(&result["holder"], &owner) {
                tracing::warn!(%id, %key, "tree names no other user: the release stays pending");
                cleanup.map_err(|e| anyhow::anyhow!("cleaning workspace: {e:?}"))?;
                return Ok(Outcome::Kept);
            }
        } else {
            if exit != Some(0) {
                bail!("{}", field(&result, "error")?);
            }
            ensure!(
                result["key"] == key && result["freed"].is_boolean(),
                "invalid tree free result"
            );
        }
        self.gates.released(key, &owner);
        if owner != id {
            self.returned
                .lock()
                .unwrap()
                .insert(owner.clone(), id.into());
        }
        self.taking.lock().unwrap().remove(&owner);
        cleanup.map_err(|e| anyhow::anyhow!("cleaning workspace: {e:?}"))?;
        self.taking.lock().unwrap().remove(id);
        Ok(Outcome::Freed)
    }

    /// Whether build `id` asked for a checkout here and may still have it.
    pub(crate) fn holds(&self, id: &str) -> bool {
        self.taking.lock().unwrap().contains(id)
    }

    /// The builds that have a checkout on this host, by tree's own list.
    pub(crate) fn build_users(&self) -> Result<std::collections::BTreeSet<String>> {
        let rows = self.listed()?;
        let users = rows.as_array().context("invalid tree list")?.iter();
        Ok(users
            .filter(|row| row["host"] == self.cfg.host && row["user"]["kind"] == "build")
            .filter_map(|row| row["user"]["build"].as_str())
            .filter(|id| crate::build::check_build_id(id).is_ok())
            .map(str::to_owned)
            .collect())
    }

    // Recovery also covers a lost make/copy reply. Never give back a
    // different user's tree (including a later user of this same key).
    pub fn free_owned(&self, id: &str) -> Result<bool> {
        Ok(self.release_owned(id)? == Outcome::Freed)
    }

    pub(crate) fn release_owned(&self, id: &str) -> Result<Outcome> {
        if self.returned.lock().unwrap().contains_key(id) {
            return Ok(Outcome::Freed);
        }
        // Tree only lists the first build. A reader can also fail during preparation.
        if let Some((key, dir)) = self.gates.entry(id) {
            return self.free_at(&key, id, Some(dir), || ());
        }
        // A make or copy whose reply was lost may write its row after this list.
        if let Err(error) = self.exec.settle_tree() {
            tracing::warn!(%id, ?error, "a lost command of tree may still take a checkout");
            return Ok(Outcome::Kept);
        }
        let rows = self.listed()?;
        let rows = rows.as_array().context("invalid tree list")?;
        let mut outcome = self.recover_reader(id, rows)?;
        for row in rows {
            if row["host"] == self.cfg.host
                && row["user"]["kind"] == "build"
                && row["user"]["build"] == id
            {
                let dir = self.checkout_path(&json!({"dir":row["path"]})).ok();
                let result = self.free_at(field(row, "key")?, id, dir, || ())?;
                if result != Outcome::Freed {
                    outcome = result;
                }
            }
        }
        if outcome == Outcome::Freed {
            self.taking.lock().unwrap().remove(id);
        }
        Ok(outcome)
    }

    /// Settle any former writer before asking tree to move checkout `key`.
    pub(crate) fn before_change(&self, key: &str, borrower: Option<&Value>) -> Result<bool> {
        if self.exec.unsettled() {
            let mut others = Vec::new();
            let mut listed = false;
            for row in self.checkouts()? {
                if row.key == key {
                    // A kept writer on another user's claimed checkout
                    // cannot prevent a borrower from trying the next one.
                    if !row.user.is_null() && borrower.is_some_and(|user| *user != row.user) {
                        return Ok(false);
                    }
                    self.settle(&row.dir?)?;
                    listed = true;
                } else if let Some(dir) = row.path {
                    others.push(dir);
                }
            }
            if !listed {
                self.settle_new(Some(key), others)?;
            }
        }
        Ok(true)
    }

    pub(super) fn change_tree(&self, cmd: &str, key: &str, request: Value) -> Result<Value> {
        self.before_change(key, None)?;
        let _fence = self.fence(key);
        self.tree(cmd, &[], Some(request))
    }

    pub(super) fn take_pooled(
        &self,
        repo: &str,
        head: &str,
        user: &Value,
        cancel: &Cancel,
    ) -> Result<(String, Value)> {
        // Tree arbitrates even across builder handover. Only a definite refusal
        // of this place lets us try another checkout. On a lost reply recovery must
        // find and free this user's claim before any further make.
        for issue in FIRST_POOL_TREE..=9_999_999_999_999_999_999 {
            ensure!(!cancel.is_cancelled(), "ended");
            let key = format!("{}={repo}={issue}", self.cfg.host);
            if !self.before_change(&key, Some(user))? {
                continue;
            }
            let request = json!({"task":{"repo":repo,"issue":issue},"user":user,"at":head});
            let (exit, result) = self.tree_command("make", &[], Some(request))?;
            if exit == Some(1) && matches!(result["code"].as_str(), Some("in-use" | "removed")) {
                continue;
            }
            ensure!(exit == Some(0), "tree make: {}", field(&result, "error")?);
            return Ok((key, result));
        }
        bail!("no free artifact checkout")
    }

    /// Before tree makes a new checkout, beside the listed ones `others`. Only tree knows
    /// where it goes: to none of these, to no directory of this service (docs/placement.md),
    /// and to no other task or repository place. A command that may write into `key` (or
    /// anywhere outside known places, for `None`) must settle first.
    pub(super) fn settle_new(&self, key: Option<&str>, mut others: Vec<String>) -> Result<()> {
        // The records name what is below the root as it is configured, which can be
        // through a link.
        let service = [self.cfg.root.canonicalize()?, self.cfg.root.clone()];
        let inside = |dir: &String| service.iter().any(|s| Path::new(dir).starts_with(s));
        if self.ssh.is_none() && !others.iter().any(inside) {
            for root in &service {
                others.push(root.to_str().context("invalid root")?.into());
            }
        }
        self.exec.settle_outside_for(&others, key).map_err(not_free)
    }

    /// Look whether a former command keeps this host from making a new checkout. A remote
    /// executor ends its commands itself. Where tree gives no list, nothing shows that none does.
    pub(crate) fn look_new(&self) {
        let _one = self.looking.lock().unwrap_or_else(|e| e.into_inner());
        let mut listed = true;
        let mut keeps = || match self.checkouts() {
            Ok(rows) => {
                let dirs = rows.into_iter().filter_map(|row| row.path);
                self.settle_new(None, dirs.collect()).is_err()
            }
            Err(_) => {
                listed = false;
                true
            }
        };
        let mut refuses = self.ssh.is_none() && self.exec.unsettled() && keeps();
        let mut unproven = self.unproven.lock().unwrap();
        if let Some(unproven) = &mut *unproven {
            *unproven = !listed;
            refuses &= listed;
        }
        self.set_refuses(refuses);
    }

    pub(super) fn set_refuses(&self, refuses: bool) {
        self.refuses
            .send_if_modified(|was| std::mem::replace(was, refuses) != refuses);
    }

    /// Until [`Self::first_look_over`] a list that is not there yet refuses no checkout: the
    /// builds of this host wait for it anyway.
    pub(crate) fn await_first_look(&self) {
        *self.unproven.lock().unwrap() = Some(true);
    }

    /// Builds start from now on. A former command that no look has cleared refuses them.
    pub(crate) fn first_look_over(&self) {
        let mut unproven = self.unproven.lock().unwrap();
        if unproven.take() == Some(true) && self.ssh.is_none() && self.exec.unsettled() {
            self.set_refuses(true);
        }
    }

    /// Whether it did at the last look, and may still.
    pub(crate) fn refuses(&self) -> bool {
        *self.refuses.borrow() && self.exec.unsettled()
    }

    /// Its `changed` returns when a look found otherwise than the one before.
    pub(crate) fn refusal_changes(&self) -> tokio::sync::watch::Receiver<bool> {
        self.refuses.subscribe()
    }

    /// As after a look that found that no new checkout can be made.
    #[cfg(test)]
    pub(crate) fn refuse_new(&self) {
        self.refuses.send_replace(true);
    }

    /// The key and directory of each checkout that tree lists for this host.
    pub(super) fn checkouts(&self) -> Result<Vec<ListedCheckout>> {
        let rows = self.listed()?;
        let mut found = Vec::new();
        for row in rows.as_array().context("invalid tree list")? {
            if row["host"] == self.cfg.host {
                let input = json!({"dir":row["path"]});
                let dir = self.checkout_dir(&input);
                let path = match &dir {
                    Ok(dir) => Some(dir.clone()),
                    Err(_) => self.checkout_path(&input).ok(),
                };
                found.push(ListedCheckout {
                    key: field(row, "key")?.to_owned(),
                    dir,
                    path,
                    user: row["user"].clone(),
                });
            }
        }
        Ok(found)
    }

    /// Before tree removes the checkouts of `place`.
    pub(crate) fn settle_place(&self, place: &str) -> Result<()> {
        if self.exec.unsettled() {
            for ListedCheckout { key, dir, .. } in self.checkouts()? {
                if key
                    .strip_prefix(place)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
                {
                    self.settle(&dir?)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn settle(&self, dir: &str) -> Result<()> {
        self.exec.settle(Some(dir)).map_err(not_free)
    }

    pub fn take(&self, record: &Value, cancel: &Cancel) -> Result<(Workspace, String)> {
        let (ws, key, _, _) = self.take_slot(record, cancel)?;
        Ok((ws, key))
    }

    pub(super) fn take_slot(
        &self,
        record: &Value,
        cancel: &Cancel,
    ) -> Result<(Workspace, String, SlotUse, Option<String>)> {
        let id = field(record, "id")?;
        let repo = field(record, "repo")?;
        let head = field(record, "head").context("a pushed head is required")?;
        let user = json!({"kind":"build","build":id});
        let purpose = field(record, "purpose")?;
        let main = pooled(record);
        let mut expected = format!("{}={repo}", self.cfg.host);
        let mut base_sha = None;
        self.taking.lock().unwrap().insert(id.into());
        let result = if main {
            let (key, checkout) = self.take_pooled(repo, head, &user, cancel)?;
            expected = key;
            checkout
        } else {
            let issue = task_issue(record).context("no task")?;
            expected.push_str(&format!("={issue}"));
            let task = json!({"repo":repo,"issue":issue});
            // Tree makes a removed place again only for a later life of the task.
            let life = &request::asked_body(&record["asked"])["life"];
            let of_life = |mut request: Value| {
                if !life.is_null() {
                    request["life"] = life.clone();
                }
                request
            };
            if let Some(key) = request::asked_body(&record["asked"])["tree"].as_str() {
                let purpose = key
                    .strip_prefix(&format!("{expected}="))
                    .context("wrong task tree")?;
                ensure!(matches!(purpose, "test" | "debug"), "invalid role tree");
                expected = key.to_owned();
                self.change_tree(
                    "copy",
                    &expected,
                    of_life(json!({"task":task,"user":user,"purpose":purpose,"at":head})),
                )?
            } else if probes(record) {
                expected.push_str("=test");
                self.change_tree(
                    "copy",
                    &expected,
                    of_life(json!({"task":task,"user":user,"purpose":"test","at":head})),
                )?
            } else if let Some(base) = record[if purpose == "ready" {
                "ready_main"
            } else {
                "base"
            }]
            .as_str()
            {
                crate::check_head(base)?;
                base_sha = Some(base.to_owned());
                let merge = json!({"head":head,"base":base});
                let trees = self.listed()?;
                let worked = trees
                    .as_array()
                    .context("invalid tree list")?
                    .iter()
                    .any(|t| {
                        let same_place = t["key"] == expected
                            || (t["host"] == self.cfg.host
                                && t["task"] == task
                                && t["kind"] == "task");
                        same_place && (record["gate_place"] != true || !t["user"].is_null())
                    });
                if worked {
                    expected.push_str("=gate");
                    self.change_tree(
                        "copy",
                        &expected,
                        of_life(json!({"task":task,"user":user,"purpose":"gate","merge":merge})),
                    )?
                } else {
                    self.change_tree(
                        "make",
                        &expected,
                        of_life(json!({"task":task,"user":user,"create":{"kind":"implement","title":""},"merge":merge})),
                    )?
                }
            } else {
                self.change_tree(
                    "make",
                    &expected,
                    of_life(json!({"task":task,"user":user,"at":head})),
                )?
            }
        };
        ensure!(result["key"] == expected, "tree gave another checkout");
        if let Some(opening) = result["opening"].as_str().filter(|_| !main) {
            let mut openings = self.openings.lock().unwrap();
            openings.insert(id.into(), opening.into());
        }
        let dir = self.checkout_dir(&result)?;
        // tree has named the place of a new checkout only now.
        self.settle(&dir)?;
        let src = format!("{dir}/src");
        self.fetch_main(&src, repo, cancel)?;
        if main {
            self.git(&src, &["merge-base", "--is-ancestor", head, "origin/main"])?;
            ensure!(
                self.git(&src, &["rev-parse", "HEAD"])? == head,
                "tree is not at requested main head"
            );
        }
        if record["purpose"] == "custom"
            && let Some(parent) = record["asked"]["request"]["env"]["about"]["head"].as_str()
        {
            self.git(&src, &["merge-base", "--is-ancestor", parent, head])?;
        }
        let cold = gates::cold(record);
        let (build, slot, slot_reason) = self.select_build_slot(&dir, id, cold)?;
        let ws = self.tree_workspace(&dir, id, build, base_sha)?;
        Ok((ws, expected, slot, slot_reason))
    }

    pub(super) fn tree_workspace(
        &self,
        dir: &str,
        id: &str,
        build: String,
        base_sha: Option<String>,
    ) -> Result<Workspace> {
        let ws = Workspace {
            src: format!("{dir}/src"),
            build,
            tmp: format!("{dir}/tmp/{id}"),
            job: Some(dir.to_owned()),
            clone: None,
            slot: true,
            base_sha,
        };
        self.workspaces
            .lock()
            .unwrap()
            .insert(id.into(), ws.clone());
        self.prepare_tree(&ws.build, &ws.tmp)?;
        Ok(ws)
    }
}

/// Whether the custom build `record` is of a commit on top of the task's, which has a copy.
fn probes(record: &Value) -> bool {
    let of = &record["asked"]["request"]["env"]["about"]["head"];
    record["purpose"] == "custom" && of.is_string() && *of != record["head"]
}

/// Whether what the build `record` compiled is where the next one of the task's own checkout
/// looks for it: it had neither a copy of that checkout nor an output directory of its own.
pub(crate) fn warms_task(record: &Value) -> bool {
    request::asked_body(&record["asked"])["tree"].is_null()
        && !probes(record)
        // A merge beside the author's tree is in a copy.
        && record["gate_place"] != false
        && !gates::cold(record)
}

/// Whether tree's `holder` is a valid user other than the build `owner`
/// (cmd.tree.free.v1). Tree's `error` is for a person and proves nothing.
pub(super) fn other_user(holder: &Value, owner: &str) -> bool {
    let id = |kind: &str| holder[kind].as_str().unwrap_or_default();
    let only = |parts: &[&str]| {
        ["seat", "turn", "build", "run"]
            .iter()
            .all(|part| parts.contains(part) || holder.get(*part).is_none())
    };
    let is_build = |id| crate::build::check_build_id(id).is_ok();
    match holder["kind"].as_str() {
        Some("build") => only(&["build"]) && is_build(id("build")) && id("build") != owner,
        // A test run's id has the form of a build's.
        Some("run") => only(&["run"]) && is_build(id("run")),
        Some("turn") => {
            only(&["seat", "turn"])
                && is_turn_id(id("turn"))
                && serde_json::from_value::<hgl_ai_kit::hub::Seat>(holder["seat"].clone()).is_ok()
        }
        _ => false,
    }
}
