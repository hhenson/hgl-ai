//! The builder's checkout at an exact commit and its copy-on-write build output.
use super::*;
/// `source`'s whole tree at `target` (which must not exist) in one `clonefile(2)`,
/// sharing its blocks: APFS only.
#[cfg(target_os = "macos")]
fn clone_tree(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    /// `CLONE_NOFOLLOW`: a link at `source` is cloned as a link, not followed.
    const CLONE_NOFOLLOW: u32 = 0x0001;
    let source = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let target = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: both are valid C strings for the call's duration.
    if unsafe { libc::clonefile(source.as_ptr(), target.as_ptr(), CLONE_NOFOLLOW) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn clone_tree(_source: &Path, _target: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

use crate::place::{Actor, Place, User, build_id, invalid, parse, real_dir, turn_id};
use crate::reopen::Life;
use crate::submodule::Fill;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Delivery {
    stream_created: Option<i128>,
    seq: u64,
}
#[derive(Deserialize)]
struct Merge {
    head: String,
    base: String,
}
/// The recovery form: the turn of the same seat whose round end is owed.
#[derive(Deserialize)]
struct Recover {
    turn: String,
}
#[derive(Deserialize)]
struct Ask {
    user: Value,
    task: Option<TaskKey>,
    repo: Option<String>,
    at: Option<String>,
    merge: Option<Merge>,
    create: Option<Create>,
    purpose: Option<String>,
    from_build: Option<String>,
    life: Option<u64>,
    recover: Option<Recover>,
}

impl Ask {
    fn implement_head<'a>(&self, create: &'a Value) -> Option<&'a str> {
        create["head"]
            .as_str()
            .filter(|_| matches!(self.create, Some(Create::Implement { .. })))
    }

    /// The one other user whose claim `user` replaces.
    fn owed(&self, user: &User) -> Option<User> {
        match (&self.recover, user) {
            (Some(Recover { turn }), User::Turn { seat, .. }) => Some(User::Turn {
                seat: seat.clone(),
                turn: turn.clone(),
            }),
            _ => None,
        }
    }

    fn validate(&self, request: &Value, user: &User, copy: bool) -> Result<Option<Delivery>> {
        // Optional fields stay in the transcript even on paths that do not
        // use them to select a checkout. Validate before taking a claim.
        if let Some(seat) = request.get("seat")
            && !seat.as_str().is_some_and(|name| valid_name(name, true))
        {
            return Err(invalid("invalid seat"));
        }
        if let Some(repo) = request.get("repo") {
            check_task_repo(repo.as_str().ok_or_else(|| invalid("invalid repo"))?)?;
        }
        if [
            "at",
            "merge",
            "task",
            "create",
            "from_build",
            "life",
            "recover",
        ]
        .iter()
        .any(|k| request.get(k).is_some_and(Value::is_null))
        {
            return Err(invalid("null tree request field"));
        }
        if let Some(at) = &self.at {
            check_head(at)?
        }
        if let Some(m) = &self.merge {
            check_head(&m.head)?;
            check_head(&m.base)?;
            if self.at.is_some() {
                return Err(invalid("choose either at or merge"));
            }
        }
        if let Some(task) = &self.task {
            check_task_repo(&task.repo)?;
            place::number(&task.issue.to_string())?;
        }
        if self.life.is_some() && (self.life == Some(0) || self.task.is_none()) {
            return Err(invalid("invalid life"));
        }
        if let Some(Recover { turn }) = &self.recover
            && (copy
                || self.create.is_none()
                || !matches!(user, User::Turn { .. })
                || !turn_id(turn))
        {
            return Err(invalid("invalid recover"));
        }
        if let Some(id) = &self.from_build
            && !build_id(id)
        {
            return Err(invalid("invalid from_build"));
        }
        if copy {
            self.task
                .as_ref()
                .ok_or_else(|| invalid("copy needs a task"))?;
            if self.create.is_some() {
                return Err(invalid("copy takes at or merge, not create"));
            }
            match self.purpose.as_deref() {
                Some("gate") if self.merge.is_some() && user.build() => {}
                Some("test" | "debug") => {
                    if self.merge.is_some() {
                        // Roles checks the pair against the gate result. Tree
                        // checks the build id and the evidence available in Git.
                        if self.from_build.is_none() {
                            return Err(invalid("gate replay requires from_build"));
                        }
                    } else if self.at.is_none() {
                        return Err(invalid("missing at"));
                    }
                }
                _ => return Err(invalid("expected test, debug or a gate build with merge")),
            }
            return Ok(None);
        }
        if self.merge.is_some() && !user.build() {
            return Err(invalid("only builds merge"));
        }
        if user.review() && self.at.is_none() {
            return Err(invalid("a review requires at"));
        }
        match request
            .get("kind")
            .map(Value::as_str)
            .unwrap_or(Some("task"))
        {
            Some("main")
                if user.build()
                    && self.repo.is_some()
                    && self.task.is_none()
                    && self.create.is_none()
                    && request.get("seat").is_none()
                    && self.merge.is_none() =>
            {
                Ok(None)
            }
            Some("task")
                if self.task.is_some()
                    && self.at.is_some() != self.create.is_some()
                    && !matches!(self.create, Some(Create::Review { .. })) =>
            {
                let create = &request["create"];
                if matches!(self.create, Some(Create::Implement { .. }))
                    && create.get("head").is_some()
                    && (self.recover.is_some()
                        || !matches!(
                            user,
                            User::Turn { seat: Actor::Worker { role, .. }, .. }
                                if matches!(role.as_str(), "impl" | "pin")
                        ))
                {
                    return Err(invalid(
                        "implement head requires a writer turn without recover",
                    ));
                }
                Self::validate_create(create)
            }
            _ => Err(invalid("invalid make request")),
        }
    }

    fn validate_create(create: &Value) -> Result<Option<Delivery>> {
        for key in ["branch", "base"] {
            if let Some(v) = create.get(key) {
                check_branch(
                    v.as_str()
                        .ok_or_else(|| invalid("invalid branch or base"))?,
                )?;
            }
        }
        if let Some(heads) = create.get("verdict_heads") {
            for head in parse::<Vec<String>>(heads)? {
                check_head(&head)?;
            }
        }
        if let Some(head) = create.get("head") {
            check_head(head.as_str().ok_or_else(|| invalid("invalid head"))?)?;
        }
        if create.get("title").is_some_and(|v| !v.is_string())
            || create.get("stamp").is_some_and(|v| !v.is_object())
            || create
                .get("refuse_unknown_branch")
                .is_some_and(|v| !v.is_boolean())
            || create
                .get("delivery")
                .and_then(|d| d.get("stream_created"))
                .is_some_and(Value::is_null)
        {
            return Err(invalid("invalid create fields"));
        }
        create.get("delivery").map(parse).transpose()
    }
}

impl Trees {
    pub(crate) fn take(&self, request: &Value, copy: bool) -> Result<Value> {
        let ask: Ask = parse(request)?;
        let user = User::read(&ask.user)?;
        let delivery = ask.validate(request, &user, copy)?;
        let mut key = if let Some(task) = &ask.task {
            tree_key(&self.host, &Seat::default(), task, false)
        } else {
            let repo = ask.repo.as_deref().unwrap();
            format!("{}={repo}", self.host)
        };
        if copy {
            key.push('=');
            key.push_str(ask.purpose.as_ref().unwrap())
        }
        let p = Place::parse(self, &key)?;
        let taken = self.take_place(&p, ask, request, (&user, delivery), copy);
        self.past(&p, taken)
    }

    fn take_place(
        &self,
        p: &Place,
        mut ask: Ask,
        request: &Value,
        (user, delivery): (&User, Option<Delivery>),
        copy: bool,
    ) -> Result<Value> {
        let key = &p.key;
        let _held = self.inspect_lock(&p.root)?;
        if p.task.is_none() && real_dir(&p.retired())? {
            let _guard = self.lock_clone(&p.repo)?;
            self.finish_place(p)?;
        }
        // Whose claim may stand there: the user's own, or that of the turn it recovers. That
        // one stays until the new claim replaces it, so a recovery that fails can be retried.
        let owed = ask.owed(user);
        let holder = match &owed {
            Some(owed) if p.owner()?.as_ref() == Some(owed) => owed,
            _ => user,
        };
        if p.task.is_some() {
            self.admit(p, ask.life, holder, &|life| {
                self.check_branch_known(p, &ask, request, holder, life)
            })?;
        } else {
            // Clears a stale journal of the main tree.
            p.removed()?;
        }
        if !copy
            && ask.at.is_some()
            && let Some(own) = self.own_reading(p, user)?
        {
            return self.take_reading(p, &own, &ask, user);
        }
        p.check_user(Some(holder))?;
        let dir = &p.dir;
        let exists = real_dir(dir)?;
        if exists {
            for sub in ["src", "tmp", "build"] {
                real_dir(&dir.join(sub))?;
            }
        }
        let reused = exists && p.recorded()?;
        if exists && !reused {
            self.recover_partial(p)?;
        }
        if reused {
            self.ready_submodules(p, ask.implement_head(&request["create"]).is_none())?;
        }
        let mut result = json!({"key":key,"dir":dir,"reused":reused});
        if let Some(task) = &p.task {
            // A build or test run can be the first user on this host. Resolve
            // its branch as for a worker, but leave the checkout movable until
            // an implementor actually takes the tree.
            if !copy
                && ask.merge.is_none()
                && !matches!(user, User::Turn { .. })
                && let Some(what) = ask.create.as_ref()
                && (!reused || p.file(task)?.review)
            {
                let branch = self.branch_for(p, task, what, &request["create"])?;
                let _guard = self.lock_clone(&task.repo)?;
                let clone = self.ensure_clone(&task.repo)?;
                let head = self.branch_start(&clone, what, &branch, &request["create"])?;
                if matches!(what, Create::PullRequest { .. }) {
                    result["pushed_pr_head"] = json!(head);
                }
                ask.at = Some(head);
            }
            let file = if !copy && ask.merge.is_none() && ask.at.is_none() {
                // Refresh may advance a branch, set its upstream and rewrite
                // task.json. A build or run must qualify before any of that.
                let non_turn = !matches!(user, User::Turn { .. });
                if non_turn && reused {
                    self.check_worker_input(p, &p.file(task)?)?;
                }
                let recovers = ask.recover.is_some() && reused && !p.file(task)?.review;
                match self.worker(p, task, &ask, request, delivery) {
                    Err(TreeError::RefreshBlocked { why, files, .. }) if recovers => {
                        // Its submodules stay as they are too.
                        let _guard = self.lock_clone(&p.repo)?;
                        self.guard_place(p)?;
                        result["refresh"] = json!({"blocked":why,"files":files});
                        p.file(task)?
                    }
                    made => {
                        let made = made?;
                        // Only a turn can repair what it finds.
                        if let Some(head) = ask.implement_head(&request["create"]) {
                            let _guard = self.lock_clone(&p.repo)?;
                            self.check_exact_worker(dir, &made.file, head)?;
                            self.checkout_is_clean(&dir.join("src"), head)?;
                            self.fill_locked(p, Fill::Worker)?;
                            self.check_exact_worker(dir, &made.file, head)?;
                            self.checkout_is_clean(&dir.join("src"), head)?;
                            p.keep_head(head)?;
                        } else {
                            self.fill_place(p, if non_turn { Fill::Copy } else { Fill::Worker })?;
                        }
                        result["reused"] = made.reused.into();
                        if non_turn {
                            self.check_worker_input(p, &made.file)?;
                        }
                        if let Some(head) = made.pushed_pr_head {
                            result["pushed_pr_head"] = head.into()
                        }
                        made.file
                    }
                }
            } else {
                self.checkout(p, task, &ask, reused)?.0
            };
            result["file"] = json!(file);
            result["opening"] = p.keep_opening()?.into();
            let saved = p.earlier_saved()?;
            if !saved.is_empty() {
                result["saved"] = json!(saved);
            }
        } else {
            self.main_tree(p, ask.at.as_deref(), reused)?;
            self.fill_place(p, Fill::Copy)?;
        }
        clean::write_fresh(dir, "user.json", user)?;
        Ok(result)
    }

    /// The tree of its own that the reader `user` gets (hgl-ai#8146): where the task's tree is
    /// a writer's, wherever that stands, or is in use. None: it takes the task's tree, as on a
    /// host where the task is not worked, or it is no reader. An error where another turn of
    /// its seat has either tree.
    fn own_reading(&self, p: &Place, user: &User) -> Result<Option<Place>> {
        let (Some(own), Some(task)) = (p.reader(user), &p.task) else {
            return Ok(None);
        };
        // A request that comes again gets the tree that the first one took. The seat's claim can
        // be on either tree: a reader of another task with the same role shares the name of `own`.
        if let Some(tree) = p.claim_for(&own, user) {
            let reads = tree.dir == own.dir;
            tree.check_user(Some(user))?;
            return Ok(reads.then_some(own));
        }
        // Nobody has it, but a release that stopped there can still be in the way.
        own.check_user(Some(user))?;
        let apart = match p.owner() {
            // Another user has it, or somebody may work there.
            Ok(Some(_)) | Err(_) => true,
            Ok(None) => real_dir(&p.dir)? && p.recorded()? && p.file(task)?.branch.is_some(),
        };
        Ok(apart.then_some(own))
    }

    /// Put the reader's `own` tree of the place `p` at the commit that it names. The task's
    /// tree is neither moved nor claimed.
    fn take_reading(&self, p: &Place, own: &Place, ask: &Ask, user: &User) -> Result<Value> {
        let claimed = own.check_user(Some(user))?;
        let task = own.task.as_ref().ok_or_else(|| invalid("missing task"))?;
        let mut reused = false;
        if real_dir(&own.dir)? {
            reused = own.recorded()? && own.file(task).is_ok() && {
                let _guard = self.lock_clone(&own.repo)?;
                self.verify_checkout(&own.dir, &own.repo).is_ok()
            };
            if reused && let Err(why) = self.ready_submodules(own, false) {
                // Its user can be at work in it.
                if claimed {
                    return Err(why);
                }
                tracing::warn!(dir = %own.dir.display(), "a reader's tree is made anew: {why}");
                reused = false;
            }
            // What a stop or a fault left there is made anew: it is nobody's work.
            if !reused {
                let _guard = self.lock_clone(&own.repo)?;
                self.remove_dir(&own.dir)?;
            }
        }
        let (file, reused) = self.checkout(own, task, ask, reused)?;
        let mut result = json!({"key":own.key,"dir":own.dir,"reused":reused,"file":file,
            "opening":p.keep_opening()?});
        let saved = p.earlier_saved()?;
        if !saved.is_empty() {
            result["saved"] = json!(saved);
        }
        clean::write_fresh(&own.dir, "user.json", user)?;
        Ok(result)
    }

    /// Drop what was left in a tree that holds no work. Requires the clone lock.
    fn reset_scratch(&self, src: &Path) -> Result<()> {
        self.git.run(src, ["reset", "--hard", "HEAD"])?;
        self.git.run(src, ["clean", "-ffdx"])?;
        Ok(())
    }

    /// After every checkout, before the user has the tree: a failure is tried again by the
    /// next `make` or `copy`, which finds the tree recorded.
    fn fill_place(&self, place: &Place, how: Fill) -> Result<()> {
        let _guard = self.lock_clone(&place.repo)?;
        self.fill_locked(place, how)
    }

    fn fill_locked(&self, place: &Place, how: Fill) -> Result<()> {
        self.guard_place(place)?;
        self.fill_submodules(&place.dir.join("src"), how)
    }

    /// What each user's checkout needs, also one that is left as it is. Requires the clone
    /// lock.
    fn guard_place(&self, place: &Place) -> Result<()> {
        self.verify_checkout(&place.dir, &place.repo)?;
        let src = place.dir.join("src");
        self.guard_stash(&self.layout.clone_dir(&place.repo)?, &src)
    }

    /// Before anything moves the checkout: its paths are still those of the stopped fill.
    fn ready_submodules(&self, place: &Place, note_pins: bool) -> Result<()> {
        let _guard = self.lock_clone(&place.repo)?;
        if self.verify_checkout(&place.dir, &place.repo).is_err() {
            // The checks that follow judge it.
            return Ok(());
        }
        let src = place.dir.join("src");
        self.drop_unfinished(&src)?;
        if note_pins
            && place.suffix != Some("gate")
            && let Err(e) = self.note_submodules(&src)
        {
            tracing::warn!(key = %place.key, "reading the submodules: {e}");
        }
        Ok(())
    }

    fn check_worker_input(&self, place: &Place, file: &TaskFile) -> Result<()> {
        let _guard = self.lock_clone(&place.repo)?;
        self.verify_checkout(&place.dir, &place.repo)?;
        let (_, tips) = self.pushed_heads(&place.dir.join("src"), &place.repo, "")?;
        // A build needs its commit on the forge now: a head kept from before will not do.
        let head = self.clean_head(&place.dir, &file.repo)?;
        if !self.published(&place.dir, file, &head, &tips)? {
            return Err(unpushed());
        }
        Ok(())
    }

    /// No record means a create may have stopped at any point, including
    /// during seeding. Only gate checkouts are disposable builder scratch.
    fn recover_partial(&self, place: &Place) -> Result<()> {
        let _guard = self.lock_clone(&place.repo)?;
        if place.partial_has_source()? {
            if place.suffix == Some("gate") {
                self.verify_checkout(&place.dir, &place.repo)?;
                return self.remove_dir(&place.dir);
            }
            let head = self.clean_head(&place.dir, &place.repo)?;
            let src = place.dir.join("src");
            // Only the primary can have saved a train tip before task.json.
            if place.suffix.is_some() || !place.kept_head(&head) {
                let (_, tips) = self.pushed_heads(&src, &place.repo, "")?;
                if !self.partial_pushed(&src, &place.repo, &head, &tips)? {
                    return Err(TreeError::BranchBlocked(
                        "unpushed HEAD in partial tree".into(),
                    ));
                }
            }
            self.keep_submodule_work(&src)?;
        }
        self.remove_dir(&place.dir)
    }

    /// A stop after a detached merge may leave no task.json to vouch for
    /// its start. Require both parents on the forge and reproduce the tree. A stop before
    /// the merge leaves the base itself, which perhaps no branch holds.
    pub(crate) fn partial_pushed(
        &self,
        src: &Path,
        repo: &str,
        head: &str,
        tips: &[String],
    ) -> Result<bool> {
        Ok(self.is_pushed(src, head, tips)?
            || self.exact_merge(src, repo, head, None, tips)?
            || self.serves(src, repo, head)?)
    }

    /// Whether the forge of `repo` hands over `commit` by its id, on a branch or not.
    fn serves(&self, src: &Path, repo: &str, commit: &str) -> Result<bool> {
        let dir = src.parent().ok_or_else(|| invalid("missing checkout"))?;
        self.served(dir, &self.remote.clone_url_for(repo), &[commit.to_owned()])
    }

    /// Bring a merge base that no branch holds into the clone, if the forge serves it. The
    /// clone's own copy proves nothing.
    fn take_served_base(&self, clone: &Path, dir: &Path, repo: &str, base: &str) -> Result<()> {
        mkdir(&dir.join("tmp"))?;
        let scratch = clean::scratch_dir(dir)?;
        self.fetch_served_commit(clone, &scratch, repo, base, "base")
            .map_err(|error| TreeError::BranchBlocked(error.to_string()))
    }

    fn fetch_served_commit(
        &self,
        clone: &Path,
        scratch: &Path,
        repo: &str,
        commit: &str,
        kind: &str,
    ) -> Result<()> {
        let url = self.remote.clone_url_for(repo);
        let ids = [commit.to_owned()];
        if !self.served_in(scratch, &url, &ids)? {
            return Err(TreeError::Refused(
                "not-on-forge",
                format!("requested {kind} is not on the forge"),
            ));
        }
        self.fetch_commits(clone, &url, &ids).map_err(|error| {
            crate::restore::probe_failure(
                &format!("could not fetch the requested {kind}"),
                "fetch",
                error,
            )
        })
    }

    pub(super) fn take_exact_head(
        &self,
        clone: &Path,
        dir: &Path,
        repo: &str,
        head: &str,
    ) -> Result<()> {
        self.fetch_exact_head(clone, &clean::scratch_dir(dir)?, repo, head)
            .map_err(|error| TreeError::BranchBlocked(error.to_string()))
    }

    /// Fetch the named head under the clone lock without opening a task place.
    pub(super) fn verify_head(&self, repo: &str, head: &str) -> Result<()> {
        let _guard = self.lock_clone(repo)?;
        let clone = self.ensure_clone(repo)?;
        self.fetch_exact_head(&clone, self.layout.root(), repo, head)
    }

    fn fetch_exact_head(&self, clone: &Path, scratch: &Path, repo: &str, head: &str) -> Result<()> {
        self.fetch_served_commit(clone, scratch, repo, head, "head")?;
        if !self.commit_object(clone, head)? {
            return Err(TreeError::Refused(
                "not-on-forge",
                "requested head is not a commit".into(),
            ));
        }
        Ok(())
    }

    /// With a task record, a merge must also join the commits it names, in
    /// order: a hook can move HEAD to an exact merge of other commits.
    fn start_pushed(
        &self,
        src: &Path,
        file: &TaskFile,
        head: &str,
        tips: &[String],
    ) -> Result<bool> {
        if self.is_pushed(src, head, tips)? {
            return Ok(true);
        }
        match (&file.main, &file.head) {
            (Some(base), Some(topic)) if file.review && head == file.start && base != topic => {
                if head == base {
                    // The base already had the topic, so there was nothing to merge.
                    return self.serves(src, &file.repo, base);
                }
                self.exact_merge(src, &file.repo, head, Some((base, topic)), tips)
            }
            _ => Ok(false),
        }
    }

    /// Whether `head` is the unchanged merge that `add_review` makes of a pushed
    /// topic and a base that is pushed or that the forge serves by its id: those
    /// `named`, or else the parents that `head` itself has.
    fn exact_merge(
        &self,
        src: &Path,
        repo: &str,
        head: &str,
        named: Option<(&str, &str)>,
        tips: &[String],
    ) -> Result<bool> {
        let info = self.git.run(
            src,
            [
                "--no-replace-objects",
                "show",
                "-s",
                "--format=%P%n%T%n%ae%n%s",
                head,
            ],
        )?;
        let lines: Vec<_> = info.lines().collect();
        let [parents, tree, "tree@example.invalid", subject] = lines.as_slice() else {
            return Ok(false);
        };
        let Some((base, topic)) = parents.split_once(' ') else {
            return Ok(false);
        };
        if named.is_some_and(|named| named != (base, topic))
            || check_head(base).is_err()
            || check_head(topic).is_err()
            || *subject != format!("Review merge of {} onto {}", &topic[..12], &base[..12])
            || !self.is_pushed(src, topic, tips)?
        {
            return Ok(false);
        }
        let merged = self.git.output(
            src,
            [
                "--no-replace-objects",
                "merge-tree",
                "--write-tree",
                base,
                topic,
            ],
        )?;
        Ok(merged.ok
            && merged.stdout.trim() == *tree
            && (self.is_pushed(src, base, tips)? || self.serves(src, repo, base)?))
    }

    /// The branch that this host has on record for the task: its standing tree's, or the one
    /// that a removed place had, with which a place that is opened again goes on.
    fn own_branch(&self, p: &Place, task: &TaskKey) -> Result<Option<String>> {
        match self.tree_branch(p, task)? {
            Some(branch) => Ok(Some(branch)),
            None => Ok(p.life()?.branch),
        }
    }

    fn tree_branch(&self, p: &Place, task: &TaskKey) -> Result<Option<String>> {
        if !p.dir.join(TASK_FILE).is_file() {
            return Ok(None);
        }
        let file = p.file(task)?;
        Ok(file.branch.filter(|_| !file.review))
    }

    /// With `refuse_unknown_branch`, refuse where no branch is named or on record: no ref on the
    /// forge proves whose it is. `life` is the place's record before the request is let in, so
    /// the refusal changes nothing. Whoever has the tree is named first.
    fn check_branch_known(
        &self,
        p: &Place,
        ask: &Ask,
        request: &Value,
        holder: &User,
        life: &Life,
    ) -> Result<()> {
        let create = &request["create"];
        let (Some(task), Some(Create::Implement { .. })) = (&p.task, &ask.create) else {
            return Ok(());
        };
        if create["refuse_unknown_branch"] != true || create.get("branch").is_some() {
            return Ok(());
        }
        p.look_user(Some(holder))?;
        if life.branch.is_some() || real_dir(&p.dir)? && self.tree_branch(p, task)?.is_some() {
            return Ok(());
        }
        Err(TreeError::Refused(
            "branch-unknown",
            format!(
                "the branch of {}#{} is not known on this host, and the request names none",
                task.repo, task.issue
            ),
        ))
    }

    fn branch_for(
        &self,
        p: &Place,
        task: &TaskKey,
        what: &Create,
        create: &Value,
    ) -> Result<String> {
        let branch = match what {
            Create::Implement { title, .. } => match create.get("branch") {
                Some(b) => parse(b)?,
                None => match self.own_branch(p, task)? {
                    Some(branch) => branch,
                    None => slug::branch_name(
                        &self.remote.branch_prefix,
                        task.issue,
                        &slug::note_slug(title),
                    ),
                },
            },
            Create::PullRequest { branch, .. } => branch.clone(),
            _ => return Err(invalid("invalid create")),
        };
        check_branch(&branch)?;
        Ok(branch)
    }

    fn branch_start(
        &self,
        clone: &Path,
        what: &Create,
        branch: &str,
        create: &Value,
    ) -> Result<String> {
        if let Create::PullRequest { verdict_heads, .. } = what {
            Ok(self.verified_tip(clone, branch, verdict_heads)?.1)
        } else if self.remote_heads(clone)?.iter().any(|b| b == branch) {
            Ok(self.fetch_pr_tip(clone, branch)?.1)
        } else {
            self.rev(clone, &self.resolve_base(clone, create["base"].as_str())?)
        }
    }

    fn worker(
        &self,
        p: &Place,
        task: &TaskKey,
        ask: &Ask,
        request: &Value,
        delivery: Option<Delivery>,
    ) -> Result<Created> {
        let what = ask.create.as_ref().unwrap();
        let create = &request["create"];
        let branch = self.branch_for(p, task, what, create)?;
        if p.dir.join(TASK_FILE).is_file() {
            let f = p.file(task)?;
            self.verify_checkout(&p.dir, &task.repo)?;
            if !f.review
                && create.get("branch").is_some()
                && matches!(what, Create::Implement { .. })
                && f.branch.as_deref() != Some(&branch)
            {
                if ask.recover.is_some() {
                    return Err(TreeError::refresh_blocked(format!(
                        "requested branch {} is not the tree's own",
                        refresh_label(&branch)
                    )));
                }
                return Err(TreeError::BranchBlocked(format!(
                    "requested branch differs from the working tree: where the checkout is \
                         on it, `hgl-ai bridge override tree set-branch {} {} --reason TEXT` \
                         records it",
                    p.key,
                    refresh_label(&branch)
                )));
            }
        }
        let head = ask.implement_head(create);
        let source = match head {
            Some(head) => ImplementBranch::Exact {
                branch: &branch,
                head,
            },
            None => ImplementBranch::Named(&branch),
        };
        let made = self.create_for_checked(
            &Seat::default(),
            task,
            what,
            delivery.map(|d| (d.stream_created, d.seq)),
            source,
        )?;
        if head.is_none()
            && made.reused
            && matches!(what, Create::Implement { .. })
            && let Refresh::Blocked {
                why,
                files,
                omitted_files,
            } = self.refresh_branch(&made.dir, &made.file)?
        {
            // A turn that recovers gets the tree, and its reason names no override.
            if ask.recover.is_none() && why.starts_with("HEAD is on branch") {
                return Err(TreeError::BranchBlocked(format!(
                    "{why}: `hgl-ai bridge override tree set-branch {} BRANCH --reason TEXT` \
                     makes a pushed branch the tree's own",
                    p.key
                )));
            }
            return Err(TreeError::RefreshBlocked {
                why,
                files,
                omitted_files,
            });
        }
        Ok(made)
    }

    fn check_exact_worker(&self, dir: &Path, file: &TaskFile, head: &str) -> Result<()> {
        self.verify_checkout(dir, &file.repo)?;
        let src = dir.join("src");
        let branch = file
            .local()
            .ok_or_else(|| invalid("missing writable branch"))?;
        check_branch(branch)?;
        if self.head_ref(&src)?.as_deref() != Some(format!("refs/heads/{branch}").as_str()) {
            return Err(TreeError::BranchBlocked(
                "HEAD is not on the tree's own branch".into(),
            ));
        }
        let current = self.head_and_state(&src)?;
        if current != head {
            return Err(TreeError::BranchBlocked(format!(
                "the working tree stands at {current}"
            )));
        }
        Ok(())
    }

    pub(crate) fn verify_checkout(&self, dir: &Path, repo: &str) -> Result<()> {
        let src = dir.join("src");
        let clone = self.layout.clone_dir(repo)?;
        if !real_dir(&src)? || !real_dir(&clone)? {
            return Err(invalid("missing checkout or clone"));
        }
        let link = src.join(".git");
        let pointer = read_regular(&link).map_err(|e| TreeError::io(&link, e))?;
        let git_dir = Path::new(
            pointer
                .trim_end()
                .strip_prefix("gitdir: ")
                .ok_or_else(|| invalid("invalid worktree pointer"))?,
        );
        if !real_dir(&clone.join("worktrees"))?
            || git_dir.parent() != Some(clone.join("worktrees").as_path())
            || !real_dir(git_dir)?
            || read_regular(&git_dir.join("gitdir"))
                .ok()
                .as_deref()
                .map(str::trim_end)
                .map(Path::new)
                != Some(&link)
        {
            return Err(invalid("checkout does not belong to its registered clone"));
        }
        Ok(())
    }
    pub(crate) fn clean_head(&self, dir: &Path, repo: &str) -> Result<String> {
        self.verify_checkout(dir, repo)?;
        let src = dir.join("src");
        let head = self.head_and_state(&src)?;
        self.checkout_is_clean(&src, &head)?;
        Ok(head)
    }
    pub(crate) fn safe_to_move(
        &self,
        dir: &Path,
        file: &TaskFile,
        tips: &[String],
    ) -> Result<String> {
        let head = self.clean_head(dir, &file.repo)?;
        if !self.proved(dir, file, &head, tips)? {
            return Err(unpushed());
        }
        Ok(head)
    }

    /// Validate both refs independently before moving a checkout to a verified resume head.
    pub(super) fn exact_move_source(
        &self,
        clone: &Path,
        dir: &Path,
        file: &TaskFile,
    ) -> Result<(String, Option<String>)> {
        let head = self.clean_head(dir, &file.repo)?;
        let (_, tips) = self.pushed_heads(clone, &file.repo, "")?;
        let src = dir.join("src");
        let kept = |id: &str| place::kept_head(dir, id);
        if !kept(&head)
            && !self.start_pushed(&src, file, &head, &tips)?
            && !self.serves(&src, &file.repo, &head)?
        {
            return Err(unpushed());
        }
        let mut old = None;
        if let Some(local) = file.local() {
            check_branch(local)?;
            if self
                .live_tree_of(clone, &file.repo, local, Some(dir))?
                .is_some()
            {
                return Err(TreeError::BranchBlocked(
                    "another tree holds the local branch".into(),
                ));
            }
            old = self.direct_branch_tip(&src, &format!("refs/heads/{local}"))?;
            if let Some(tip) = old.as_deref()
                && !kept(tip)
                && !self.is_pushed(&src, tip, &tips)?
                && !self.serves(&src, &file.repo, tip)?
            {
                return Err(unpushed());
            }
        }
        // The old worktree has passed its cleanliness check, including .gitmodules.
        if let Err(e) = self.note_submodules(&src) {
            tracing::warn!(repo = %file.repo, issue = file.issue, "reading the submodules: {e}");
        }
        Ok((head, old))
    }

    /// [`Trees::published`], where a head that this place proved before still counts: its
    /// branch can be rebased or gone since (hgl-ai#3056). Another local tip needs the forge.
    pub(crate) fn proved(
        &self,
        dir: &Path,
        file: &TaskFile,
        head: &str,
        tips: &[String],
    ) -> Result<bool> {
        if !place::kept_head(dir, head) {
            return self.published(dir, file, head, tips);
        }
        let src = dir.join("src");
        match self.local_tip(&src, file)? {
            Some(tip) if tip != head => self.is_pushed(&src, &tip, tips),
            _ => Ok(true),
        }
    }

    pub(crate) fn published(
        &self,
        dir: &Path,
        file: &TaskFile,
        head: &str,
        tips: &[String],
    ) -> Result<bool> {
        let src = dir.join("src");
        if !self.start_pushed(&src, file, head, tips)? {
            return Ok(false);
        }
        if let Some(tip) = self.local_tip(&src, file)? {
            return self.is_pushed(&src, &tip, tips);
        }
        Ok(true)
    }

    pub(crate) fn local_tip(&self, src: &Path, file: &TaskFile) -> Result<Option<String>> {
        if let Some(local) = file.local() {
            check_branch(local)?;
            let name = format!("refs/heads/{local}");
            if self.has_ref(src, &name)? {
                return self.rev(src, &name).map(Some);
            }
        }
        Ok(None)
    }

    /// The task's record, and whether the tree that stood there was used again.
    fn checkout(
        &self,
        p: &Place,
        task: &TaskKey,
        ask: &Ask,
        mut reused: bool,
    ) -> Result<(TaskFile, bool)> {
        let _guard = self.lock_clone(&task.repo)?;
        let clone = self.ensure_clone(&task.repo)?;
        let (head, base) = if let Some(m) = &ask.merge {
            (&m.head, &m.base)
        } else {
            let at = ask.at.as_ref().ok_or_else(|| invalid("missing head"))?;
            (at, at)
        };
        let dir = &p.dir;
        let replay = ask.merge.is_some() && matches!(p.suffix, Some("test" | "debug"));
        let (main, tips) =
            self.pushed_heads(&clone, &task.repo, if replay { "main" } else { "" })?;
        // Validation permits only a builder to merge in the primary or gate
        // place. A replay or an `at` always needs a branch, even on reuse.
        let gate = ask.merge.is_some()
            && !replay
            && ask.from_build.is_none()
            && matches!(ask.purpose.as_deref(), None | Some("gate"));
        let staged =
            gate && !(self.commit_object(&clone, head)? && self.is_pushed(&clone, head, &tips)?);
        if staged {
            self.take_staged_head(&clone, &task.repo, head, base)?;
        } else if !gate {
            self.prove_pushed(&clone, head, &tips, "requested head is not pushed")?;
        }
        if replay {
            self.prove_pushed(&clone, base, &[main], "gate replay base is not on main")?;
        } else if !staged && base != head
            // Every tip is in the clone now, and so is what a branch holds.
            && !(self.has_commit(&clone, base)? && self.is_pushed(&clone, base, &tips)?)
        {
            let taken = self.take_served_base(&clone, dir, &task.repo, base);
            if !reused {
                // Only the scratch of the question: a refusal leaves no tree.
                let _ = self.remove_dir(dir);
            }
            taken?;
        }
        let old = if reused {
            let f = p.file(task)?;
            if p.suffix.is_none() && f.branch.is_some() {
                let current = self.clean_head(dir, &task.repo)?;
                if ask.merge.is_some() || current != *head {
                    return Err(TreeError::Refused(
                        "not-at-head",
                        format!("the working tree stands at {current}"),
                    ));
                }
                p.keep_head(&current)?;
                self.fill_locked(p, Fill::Copy)?;
                return Ok((f, true));
            }
            if p.scratch() {
                self.verify_checkout(dir, &task.repo)?;
                // The commit is proved by now: a refused `make` leaves what its user has there.
                let src = dir.join("src");
                let ready = self
                    .reset_scratch(&src)
                    .and_then(|()| self.vacating(&src, &[base, head], Fill::Gate, || Ok(())));
                if let Err(why) = ready {
                    if p.suffix != Some(crate::place::READ) || p.owner()?.is_some() {
                        return Err(why);
                    }
                    tracing::warn!(dir = %dir.display(), "a reader's tree is made anew: {why}");
                    self.remove_dir(dir)?;
                    reused = false;
                }
            } else {
                self.safe_to_move(dir, &f, &tips)?;
            }
            reused.then_some(f)
        } else {
            None
        };
        // A reader builds nothing.
        let copied = p.suffix.is_some() && p.suffix != Some(crate::place::READ);
        let seed = if copied && !reused {
            let primary = p.primary(self)?;
            if let Some(owner) = primary.owner()?
                && owner.build()
            {
                return Err(owner.busy(&primary.key));
            }
            Some(primary.dir)
        } else {
            None
        };
        mkdir(&dir.join("tmp"))?;
        let prepare = || {
            let build = dir.join("build");
            if let Some(primary) = seed.as_deref()
                && real_dir(&primary.join("build"))?
            {
                seed_output(&primary.join("build"), &build)?;
                if drop_cmake_trees(&self.layout, &build)? {
                    seed_roots(primary, dir)?;
                }
            } else {
                mkdir(&build)?
            }
            self.git.run(&clone, ["worktree", "prune"])?;
            let mut f = self.add_review(
                &clone,
                dir,
                &Seat::default(),
                task,
                ReviewOf {
                    head,
                    base: Some(base),
                    stamp: None,
                    staged: staged.then_some(p),
                },
            )?;
            if !f.conflicts.is_empty() {
                return Err(TreeError::Refused(
                    "merge-conflict",
                    "the named commits do not merge".into(),
                ));
            }
            if let Some(old) = old {
                f.created_at = old.created_at;
                f.sessions = old.sessions;
            }
            write_task(dir, &f)?;
            // The branch can go before the user frees the tree, when its pull
            // request closes (hgl-ai#2634). A hook may have changed the merge:
            // keep only a pushed commit or the exact merge of the named commits.
            if !staged
                && !p.scratch()
                && self.start_pushed(&dir.join("src"), &f, &f.start, &tips)?
            {
                p.keep_head(&f.start)?;
            }
            Ok(f)
        };
        let result = prepare();
        if result.is_err() && !reused {
            let _ = self.remove_dir(dir);
            let _ = self.git.output(&clone, ["worktree", "prune"]);
        }
        let file = result?;
        // A hook can move HEAD or change the index. Leave such work for
        // inspection before following any submodule pins.
        if staged
            && (file.start != *head
                || !self.git.check(
                    &dir.join("src"),
                    [
                        "--no-replace-objects",
                        "diff-index",
                        "--cached",
                        "--quiet",
                        head,
                        "--",
                    ],
                )?)
        {
            return Err(TreeError::BranchBlocked(
                "checkout moved from the staged head".into(),
            ));
        }
        self.fill_locked(p, if p.scratch() { Fill::Gate } else { Fill::Copy })?;
        if staged {
            // A hook can also edit just the working files. Judge them with
            // submodules in place, outside the cleanup of a failed prepare.
            self.checkout_is_clean(&dir.join("src"), head)?;
        }
        Ok((file, reused))
    }

    fn main_tree(&self, p: &Place, at: Option<&str>, reused: bool) -> Result<()> {
        let _guard = self.lock_clone(&p.repo)?;
        let clone = self.ensure_clone(&p.repo)?;
        let (main, _) = self.pushed_heads(&clone, &p.repo, "main")?;
        let start = at.unwrap_or(&main);
        self.prove_pushed(
            &clone,
            start,
            std::slice::from_ref(&main),
            "commit is not on main",
        )?;
        let src = p.dir.join("src");
        if reused {
            self.clean_head(&p.dir, &p.repo)?;
            let args = ["checkout", "--no-overwrite-ignore", "--detach", start];
            self.vacating(&src, &[start], Fill::Copy, || self.git.run(&src, args))?;
        } else {
            for sub in ["build", "tmp"] {
                mkdir(&p.dir.join(sub))?
            }
            self.git.run(&clone, ["worktree", "prune"])?;
            self.git.run(
                &clone,
                [
                    "worktree",
                    "add",
                    "--quiet",
                    "--detach",
                    src.to_str().ok_or_else(|| invalid("invalid path"))?,
                    start,
                ],
            )?;
        }
        if self.rev(&src, "HEAD")? != start {
            return Err(invalid("main checkout at wrong head"));
        }
        Ok(())
    }
}

pub(crate) fn unpushed() -> TreeError {
    TreeError::BranchBlocked("unpushed commit in checkout or local branch".into())
}

/// The builder's record of the roots that `build` was made with. The builder judges what it
/// says, and starts cold without one.
const BUILD_ROOTS: &str = "tmp/build-generation";

/// Copy the record that describes the seeded output of `primary` into the new checkout
/// `dir`, whole or not at all: the start of a damaged one could read as valid. One that is
/// missing or cannot be read stops no checkout.
fn seed_roots(primary: &Path, dir: &Path) -> Result<()> {
    match real_dir(&primary.join("tmp")) {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(e) => {
            tracing::warn!("looking for the build's roots: {e}");
            return Ok(());
        }
    }
    let source = primary.join(BUILD_ROOTS);
    let record = match read_record(&source) {
        Ok(record) => record,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(record = %source.display(), "reading the build's roots: {e}");
            }
            return Ok(());
        }
    };
    let target = dir.join(BUILD_ROOTS);
    std::fs::write(&target, record).map_err(|e| TreeError::io(&target, e))
}

/// CMake and Ninja can name sources the macOS sandbox denies to another checkout.
/// Return whether the copy retained the build root and can use its roots record.
fn drop_cmake_trees(layout: &Layout, build: &Path) -> Result<bool> {
    let mut pending = vec![build.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if has_cmake_marker(&dir)? {
            if dir == build {
                remove::remove_dir(layout, &dir)?;
                mkdir(build)?;
                return Ok(false);
            }
            remove::remove_seeded_child(layout, &dir)?;
            continue;
        }
        let entries = std::fs::read_dir(&dir).map_err(|e| TreeError::io(&dir, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| TreeError::io(&dir, e))?;
            let kind = entry
                .file_type()
                .map_err(|e| TreeError::io(&entry.path(), e))?;
            if kind.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(true)
}

fn has_cmake_marker(dir: &Path) -> Result<bool> {
    for name in [".ninja_deps", "CMakeCache.txt"] {
        let marker = dir.join(name);
        match marker.symlink_metadata() {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(TreeError::io(&marker, e)),
        }
    }
    Ok(false)
}

fn seed_output(source: &Path, target: &Path) -> Result<()> {
    if clone_tree(source, target).is_ok() {
        return Ok(());
    }
    let mut cp = std::process::Command::new("/bin/cp");
    if cfg!(target_os = "linux") {
        cp.arg("--reflink=auto");
    }
    let status = cp
        .arg("-R")
        .arg(source)
        .arg(target)
        .status()
        .map_err(|e| TreeError::io(source, e))?;
    if !status.success() {
        return Err(invalid("copying build output failed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn a_seeded_build_drops_nested_cmake_and_ninja_trees() {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout::new(root.path()).unwrap();
        let build = layout.root().join("build");
        for marker in [
            "native-sdk/case/.ninja_deps",
            "target/debug/build/pkg/out/build/CMakeCache.txt",
        ] {
            let file = build.join(marker);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "paths").unwrap();
        }
        fs::write(build.join("target/debug/keep"), "made").unwrap();
        symlink(root.path(), build.join("native-sdk/linked")).unwrap();

        assert!(drop_cmake_trees(&layout, &build).unwrap());
        assert!(!build.join("native-sdk/case").try_exists().unwrap());
        assert!(
            !build
                .join("target/debug/build/pkg/out/build")
                .try_exists()
                .unwrap()
        );
        assert!(build.join("target/debug/keep").is_file());
        assert!(build.join("native-sdk/linked").is_symlink());
    }

    #[test]
    fn a_seeded_build_drops_a_marked_child_under_a_read_only_parent() {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout::new(root.path()).unwrap();
        let build = layout.root().join("build");
        let parent = build.join("native-sdk");
        let case = parent.join("case");
        fs::create_dir_all(&case).unwrap();
        fs::write(case.join("CMakeCache.txt"), "paths").unwrap();
        fs::write(parent.join("keep"), "made").unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();

        let result = drop_cmake_trees(&layout, &build);
        let mode = fs::metadata(&parent).unwrap().permissions().mode();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.unwrap());
        assert_eq!(mode & 0o777, 0o555);
        assert!(!case.try_exists().unwrap());
        assert!(parent.join("keep").is_file());
    }

    #[test]
    fn a_seeded_build_with_a_root_marker_starts_empty() {
        for marker in ["CMakeCache.txt", ".ninja_deps"] {
            let root = tempfile::tempdir().unwrap();
            let layout = Layout::new(root.path()).unwrap();
            let build = layout.root().join("build");
            fs::create_dir_all(build.join("objects")).unwrap();
            fs::write(build.join(marker), "paths").unwrap();
            fs::write(build.join("objects/one.o"), "made").unwrap();

            assert!(!drop_cmake_trees(&layout, &build).unwrap());
            assert!(fs::read_dir(&build).unwrap().next().is_none(), "{marker}");
        }
    }

    #[test]
    fn a_seeded_build_keeps_all_but_the_trees_of_cmake_and_ninja() {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout::new(root.path().join("work")).unwrap();
        let build = layout.root().join("build");
        for file in [
            "out",
            "groups/a/lib",
            "groups/b/CMakeCache.txt",
            "cpp-plain/CMakeCache.txt",
            "cpp-plain/_deps/readonly/header.h",
            "cpp-fast/.ninja_deps",
        ] {
            let file = build.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "made").unwrap();
        }
        let readonly = build.join("cpp-plain/_deps/readonly");
        fs::set_permissions(readonly, fs::Permissions::from_mode(0o555)).unwrap();
        let target = root.path().join("outside");
        fs::create_dir(&target).unwrap();
        let outside = target.join("CMakeCache.txt");
        fs::write(&outside, "original").unwrap();
        symlink(&target, build.join("linked")).unwrap();
        symlink(&target, build.join("cpp-fast/linked")).unwrap();

        drop_cmake_trees(&layout, &build).unwrap();
        assert!(build.join("linked").is_symlink());
        assert_eq!(fs::read_to_string(outside).unwrap(), "original");
        for kept in ["out", "groups/a/lib"] {
            assert!(build.join(kept).is_file(), "{kept}");
        }
        for gone in ["cpp-plain", "cpp-fast", "groups/b"] {
            assert!(!build.join(gone).try_exists().unwrap(), "{gone}");
        }
    }

    #[test]
    fn a_marker_lookup_denial_stops_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout::new(root.path()).unwrap();
        let dir = layout.root().join("cpp");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o444)).unwrap();
        let marker = dir.join(".ninja_deps");
        // A privileged test runner can still search the directory.
        if marker.symlink_metadata().unwrap_err().kind() == std::io::ErrorKind::PermissionDenied {
            assert!(matches!(
                drop_cmake_trees(&layout, layout.root()),
                Err(TreeError::Io { path, source })
                    if path == marker && source.kind() == std::io::ErrorKind::PermissionDenied
            ));
        }
    }
}
