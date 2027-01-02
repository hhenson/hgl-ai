use super::*;

pub(crate) fn generated_checks(purpose: &str) -> impl Iterator<Item = &'static str> {
    let main = matches!(purpose, "artifact" | "release");
    ["change", "contracts", "units", "literals"]
        .into_iter()
        .filter(move |check| !main || *check != "change")
}

/// A built-in check as a step. It has no limit of its own, so it asks for the default.
pub(super) fn check_step(check: &str, run: &str) -> Result<crate::recipe::Step> {
    let step = json!({"name":format!("checks-{check}"),"run":run});
    Ok(serde_json::from_value(step)?)
}

/// The built-in check that asks for the most memory, and the bytes.
pub(crate) fn largest_check() -> (String, u64) {
    let checks = generated_checks("change").map(|check| {
        let step = check_step(check, "").expect("a built-in check is a step");
        (step.memcap_bytes(), step.name)
    });
    let (bytes, name) = checks.max().expect("there are built-in checks");
    (name, bytes)
}

pub(crate) fn reserved_check(step: &crate::recipe::Step) -> bool {
    step.name.starts_with("checks-")
}

pub(crate) fn add_checks(recipe: &mut Recipe, purpose: &str, main: &str) -> Result<()> {
    let mut steps = Vec::new();
    for check in generated_checks(purpose) {
        let base = if matches!(check, "change" | "contracts" | "units") {
            format!(" --base {main}")
        } else {
            String::new()
        };
        let run = format!("\"${}\" {check}{base}", driver::known::CHECKS_ENV);
        steps.push(check_step(check, &run)?);
    }
    ensure!(
        !recipe.steps.iter().any(reserved_check),
        "reserved check name"
    );
    steps.append(&mut recipe.steps);
    recipe.steps = steps;
    Ok(())
}

// The caller has intersected the decisions on main and in the candidate.
pub(crate) fn omitted(
    decisions: &[Value],
    step: &crate::recipe::Step,
    platform: Platform,
    arch: Option<&str>,
) -> bool {
    decisions.iter().any(|o| {
        (o["platform"].is_null() || o["platform"] == platform.as_str())
            && (o["arch"].is_null() || o["arch"].as_str() == arch)
            && match o["what"].as_str() {
                Some("target") => step.target.as_deref().is_some_and(|v| o["target"] == v),
                Some("package") => step.package.as_deref().is_some_and(|v| o["package"] == v),
                _ => false,
            }
    })
}

impl Lane {
    // A Ready result can pre-empt a gate checkout only when the merge
    // would keep the exact tree that passed, against this exact base.
    // The policy version keeps a key written before base markers bound
    // Ready reuse (hgl-ai#2913), or before the change chose the target
    // (hgl-ai#2688), from answering a gate. The base pins a reviewed plan.
    // `checks`: see `checks_choice`.
    pub(crate) fn ready_key(&self, b: &Value, base: &str, checks: &Value) -> Option<String> {
        let repo = b["repo"].as_str().unwrap_or_default();
        let judge = self.cfg.is_judge(repo);
        // A pass from before #7961 can lack the integration lint of the checked-out unit.
        let policy = if b["unit"] != crate::unit::REPOSITORY {
            "ready.v7"
        } else if !judge && ready_can_answer_full_gate(b) {
            "ready.v6"
        } else {
            "ready.v5"
        };
        let mut input = json!([policy, self.ready_input(b, base, checks)?]);
        // A pass from before hgl-ai#3595 has no plan of the tests, and `full` decides it.
        if b["unit"] == crate::unit::REPOSITORY {
            let full = b["full"] == true;
            input
                .as_array_mut()
                .unwrap()
                .push(json!({"plan":1,"full":full}));
        }
        // Older checks passes did not run compile with the trusted proof input.
        if driver::checks_unit(judge, b["unit"].as_str()) {
            input
                .as_array_mut()
                .unwrap()
                .push(json!({"checks_proof":1}));
        }
        // Older judged passes ran checks-units without --base, against a moving origin/main.
        if judge && !checks.is_null() {
            input.as_array_mut().unwrap().push(json!({"units_base":1}));
        }
        Some(hex::encode(Sha256::digest(input.to_string())))
    }

    pub(crate) fn ready_input(&self, b: &Value, base: &str, checks: &Value) -> Option<Value> {
        if b["unit"] == "release"
            || b["cold"] == true
            || b["measurement"] == true
            || !b["steps"].is_null()
        {
            return None;
        }
        Some(json!([
            b["repo"],
            b["unit"],
            b["head"],
            base,
            self.cfg.host,
            self.exec.kind(),
            self.platform(),
            self.cfg.toolchain,
            self.cfg.sdk,
            checks,
            self.cfg.rust_default,
            self.exec.hgraph_inventory(),
            b["keep_going"] == true
        ]))
    }

    pub(crate) fn processors(&self) -> usize {
        self.site_processors.unwrap_or(usize::MAX)
    }

    pub(super) fn check_jobs(&self, recipe: &Recipe) -> Result<()> {
        if let Some(host) = &self.admission {
            host.check_jobs(recipe, self.exec.platform())
        } else {
            let processors = self.processors();
            self.serial_jobs.read().unwrap().check_recipe(
                recipe,
                self.exec.platform(),
                &self.arch,
                processors,
            )
        }
        .map_err(anyhow::Error::msg)
    }

    /// Whether `path` below `dir` is a file of the commit `rev`.
    pub(crate) fn tracked_in(&self, src: &str, rev: &str, dir: &str, path: &str) -> bool {
        let path = crate::unit::path_in(dir, path);
        let list = ["--literal-pathspecs", "ls-tree", "-z", rev, "--", &path];
        // A directory of that name is none: `tests/unit/main.rs` gives a program `tests/unit`.
        let file = |found: String| found.starts_with("100") || found.starts_with("120000");
        self.git(src, &list).is_ok_and(file)
    }

    pub(super) fn read_recipe(
        &self,
        ws: &Workspace,
        unit: &str,
        dir: &str,
        compiling: bool,
    ) -> Result<Recipe> {
        let text = self.git(
            &ws.src,
            &[
                "show",
                &format!("HEAD:{}", crate::unit::path_in(dir, "recipe.toml")),
            ],
        )?;
        let recipe = if compiling {
            Recipe::compile_candidate(&text)
        } else {
            Recipe::parse(&text)
        }
        .map_err(crate::recipe::RecipeError::told)?;
        ensure!(
            recipe.unit.as_deref() == Some(unit),
            "recipe names another unit"
        );
        Ok(recipe)
    }

    /// `programs`: those of `units/checks` that can judge it, the newest last.
    pub fn prepare(
        &self,
        record: &Value,
        programs: &[Landed],
        cancel: &Cancel,
    ) -> Result<Prepared> {
        self.prepare_as(record, programs, cancel, false, &|_| ())
    }

    pub(crate) fn prepare_as(
        &self,
        record: &Value,
        programs: &[Landed],
        cancel: &Cancel,
        reader: bool,
        told: Told<'_>,
    ) -> Result<Prepared> {
        let packed = Value::Null;
        let b = request::asked_body(&record["asked"]);
        let head = field(record, "head")?;
        let unit = field(record, "unit")?;
        let id = field(record, "id")?;
        let repo = field(record, "repo")?;
        let purpose = field(record, "purpose")?;
        // An older builder accepted what a request is refused for now.
        request::check_tests(b)
            .map_err(|e| InvalidSteps(crate::recipe::RecipeError::Invalid(e.to_string())))?;
        let (mut ws, tree_key, slot, slot_reason) = if reader {
            self.read_gate(record)?
        } else {
            match self.take_slot(record, cancel) {
                Err(e) if e.is::<ready::Refused>() && purpose == "ready" => {
                    return Err(self
                        .conflict(record, field(record, "ready_main")?, cancel)?
                        .into());
                }
                taken => taken?,
            }
        };
        told("prepare: input");
        let mut meta = Meta {
            slot: Some(slot),
            slot_reason,
            builder_job: true,
            id: id.into(),
            repo: repo.into(),
            head: Some(head.into()),
            base: if purpose == "ready" {
                ws.base_sha.clone()
            } else {
                record["base"].as_str().map(String::from)
            },
            base_sha: ws.base_sha.clone(),
            host: self.cfg.host.clone(),
            issue: b["issue"].as_u64().filter(|&i| i > 0),
            requester: b["requester"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from),
            ..Default::default()
        };
        let sha = self.git(&ws.src, &["rev-parse", "HEAD"])?;
        let tree = self.git(&ws.src, &["rev-parse", "HEAD^{tree}"])?;
        driver::verify_input(self.exec.as_ref(), &ws, &meta, &sha, &tree)
            .map_err(|_| anyhow::anyhow!("tree failed checkout proof"))?;
        if matches!(purpose, "artifact" | "release") {
            meta.base_sha = Some(head.into());
        }
        let fetched_main = self.git(&ws.src, &["rev-parse", "origin/main"])?;
        let main = if purpose == "main" {
            ensure!(sha == head, "wrong main checkout");
            head.to_owned()
        } else if let Some(base) = &ws.base_sha {
            base.clone()
        } else if matches!(purpose, "artifact" | "release") {
            head.to_owned()
        } else if let Some(main) = record["resolved"]["main"].as_str() {
            // The former builder of this build chose it. Main only goes on from there.
            crate::check_head(main)?;
            let landed = ["merge-base", "--is-ancestor", main, fetched_main.as_str()];
            ensure!(
                main == fetched_main || self.exec.git(&ws.src, &landed).is_ok_and(|out| out.ok),
                "the main that the former builder of this build used is not on main"
            );
            main.to_owned()
        } else {
            fetched_main.clone()
        };
        let main = main.as_str();
        let proof = matches!(purpose, "gate" | "ready");
        let is_judge = self.cfg.is_judge(repo);
        // A build of purpose `main` runs no built-in check.
        let (judge, installed) = match purpose {
            "main" => (None, None),
            _ => match self.judge(repo, &ws, main, programs)? {
                Some((judge, installed)) => (Some(judge), installed),
                None => (None, None),
            },
        };
        let train = if let Some(judge) = judge.as_ref().filter(|_| proof) {
            let tip = (purpose == "gate" && sha == head).then_some((head, meta.issue));
            self.check_target(
                &ws,
                (repo, unit, purpose),
                (main, &tree),
                judge,
                tip,
                (cancel, told),
            )?
        } else {
            false
        };
        told("prepare: recipe");
        let main_dir = self.dir_at(&ws.src, main, unit)?;
        let package = crate::unit::package(unit);
        let reviewed = if self.planned_by_main_with(repo, unit, main_dir.is_some())? {
            let plan = self.reviewed(&ws.src, repo, unit, main, true)?;
            ensure!(
                !matches!(purpose, "artifact" | "release"),
                "{unit} has no artifact on main"
            );
            ensure!(
                !proof || b["steps"].is_null(),
                "a gate or Ready build of {unit} runs every step"
            );
            self.follows(&ws.src, unit, &plan)?;
            Some(plan)
        } else {
            None
        };
        let dir = match (&reviewed, main_dir) {
            (Some(plan), _) => plan.dir.clone(),
            (None, Some(main_d)) => main_d,
            (None, None) => self
                .dir_at(&ws.src, "HEAD", unit)?
                .unwrap_or_else(|| crate::unit::dir(unit)),
        };
        let package_dir = crate::unit::package_dir(unit, &dir);
        let version = self.version(&ws.src, &dir)?;
        let files = (purpose == "artifact")
            .then(|| self.landed_files(&ws.src, unit, &dir, head))
            .transpose()?;
        // Of the artifacts that are compiled with this repository's kit. It is no input of the
        // work: a person reads it.
        let kit = stamped(repo, purpose)
            .then(|| crate::history::kit_at(head, |args| self.git(&ws.src, args)))
            .transpose()?
            .flatten();
        let compiling = b["compile_only"].is_object();
        let (landed, candidate) = match &reviewed {
            Some(plan) => (plan.recipe.clone(), plan.recipe.clone()),
            None => (
                self.landed_recipe(&ws.src, repo, unit, main, false)?,
                self.read_recipe(&ws, unit, &dir, compiling)?,
            ),
        };
        ensure!(candidate.repo == repo, "wrong candidate recipe repository");
        self.check_jobs(&candidate)?;
        // A proof reads the change's, so that none lands which no artifact could be built by.
        if stamped(repo, purpose) || proof && stamped(repo, "artifact") {
            self.keeps_stamp(&ws.src, &package_dir, [&candidate, &landed])?;
        }
        let omissions = candidate.left_out.clone();
        // A head-only Ready prepares the merge base as its comparison base,
        // independent of whether whole-repository path selection later succeeds (a failed
        // diff drops `compared` and runs all steps, which must still receive the resolved
        // base so strict guards run). Record it in `base`, leaving `base_sha` absent
        // because this checkout is the original head (hgl-ai#5687).
        if purpose == "ready"
            && ws.base_sha.is_none()
            && let Some(base) = self.merge_base(&ws, main)?
        {
            ws.base_sha = Some(base.clone());
            meta.base = Some(base);
        }
        let kept_full = compile::kept_full(b);
        let whole = ((!compiling || kept_full) && whole::planned(unit, purpose))
            .then(|| {
                self.plan_whole(
                    &ws,
                    &landed,
                    &candidate,
                    main,
                    (b["full"] == true, purpose.into()),
                )
            })
            .transpose()?;
        let pins = pins::moved(&landed, &candidate);
        let mut recipe = if matches!(purpose, "iterate" | "custom") {
            candidate
        } else {
            // Both gate and Ready take only matching dependency revisions
            // from the checkout before computing the recipe revision.
            let mut recipe = landed.clone();
            pins::take(&mut recipe, &pins);
            recipe
        };
        ensure!(recipe.repo == repo, "wrong recipe repository");
        if !matches!(purpose, "iterate" | "custom") {
            self.check_jobs(&recipe)?;
        }
        let landed_resources = recipe == landed && reviewed.is_none();
        let recipe_rev = digest(&serde_json::to_vec(&recipe)?);
        meta.recipe_rev = Some(recipe_rev);
        if let Some(rev) = b["recipe_rev"].as_u64() {
            ensure!(rev == recipe_rev, "stale recipe");
        }
        if let Some(rev) = record["resolved"]["recipe_rev"].as_u64() {
            ensure!(
                rev == recipe_rev,
                "the recipe is not the one that the former builder of this build used"
            );
        }
        if proof && !pins.is_empty() {
            told("prepare: pinned repositories");
            self.pins_landed(&ws, &pins, cancel)?;
        }
        told("prepare: plan");
        let eligible = matches!(purpose, "artifact" | "release" | "gate" | "ready");
        let current_recipe = eligible
            && pins.is_empty()
            && (main == fetched_main || {
                let latest = self.landed_recipe(&ws.src, repo, unit, &fetched_main, false);
                latest.is_ok_and(|active| active == recipe)
            });
        let platform = self.exec.platform();
        let decisions: Vec<_> = recipe
            .left_out
            .iter()
            .filter(|o| landed.left_out.contains(o) && omissions.contains(o))
            .cloned()
            .collect();
        let mut planning = compare::planning(b, purpose)?;
        let mut added = Vec::new();
        let sender = record["asked"]["request"]["env"]["sender"].as_str();
        if let Some(named) = named::Named::of(b, sender) {
            // The tester says what is wrong with a file that cannot be read.
            let tests = match &reviewed {
                _ if !named.has_tests() => None,
                Some(plan) => Some(plan.tests.clone()),
                None => {
                    let path = crate::unit::path_in(&dir, "tests.toml");
                    self.git(&ws.src, &["show", &format!("HEAD:{path}")]).ok()
                }
            };
            let tests = tests.and_then(|text| Recipe::test_plan(&text).ok());
            let site = named::Site {
                platform,
                arch: Some(&self.arch),
                tracked: &|path| self.tracked_in(&ws.src, "HEAD", &dir, path),
                omitted: &|step| omitted(&decisions, step, platform, Some(&self.arch)),
            };
            added = named
                .select(&mut recipe, &mut planning.only, tests.as_ref(), &site)
                .map_err(InvalidSteps)?;
        }
        // Platform applicability belongs to the landing settings. An
        // approved target/package omission remains a step in the receipt.
        let left_out: std::collections::BTreeSet<_> = recipe
            .steps
            .iter()
            .filter(|s| s.applies(platform) && s.on_arch(Some(&self.arch)))
            .filter(|s| omitted(&decisions, s, platform, Some(&self.arch)))
            .map(|s| s.name.clone())
            .collect();
        let (main_plan, main_tests) = if purpose == "main" {
            let (plan, text) =
                self.fixed_plan(&ws.src, unit, &dir, &recipe, reviewed.as_ref(), &left_out)?;
            (Some(plan), Some(text))
        } else {
            (None, None)
        };
        recipe
            .steps
            .retain(|s| s.applies(platform) && s.on_arch(Some(&self.arch)));
        let gate_plan = kept_full.then(|| {
            compile::evidence(
                &recipe,
                whole.as_ref(),
                judge.is_some(),
                b,
                &tree,
                recipe_rev,
            )
        });
        let mut compile_archived = None;
        if compiling {
            compile::select_for(&mut recipe, b, platform, whole.as_ref(), is_judge)?;
            compile_archived = Some(compile::pin_packers(
                self,
                &ws.src,
                (package, &package_dir),
                &mut recipe,
                platform,
                whole.as_ref(),
                b,
            )?);
            ensure!(
                recipe.steps.iter().all(|s| !left_out.contains(&s.name)),
                compile::invalid("compile step omitted")
            );
        }
        // One `ls-tree` reads the kit for the key and finds the marker of integration tests.
        // The kit and the contracts have no marker, and a path in `kit` would hide its tree.
        let marker = (proof
            && unit != crate::unit::REPOSITORY
            && !crate::unit::is_area(unit)
            && b["steps"].is_null())
        .then(|| crate::unit::path_in(&package_dir, "integration.toml"));
        let mut list = vec!["ls-tree", "HEAD", "--", "kit"];
        list.extend(marker.as_deref());
        let listed = self.git(&ws.src, &list)?;
        let entry = |path: &str| {
            let found = |line: &&str| line.split_once('\t').is_some_and(|(_, at)| at == path);
            listed.lines().find(found)
        };
        let kit_tree = entry("kit").unwrap_or_default();
        let marked = marker.as_deref().and_then(entry).is_some();
        let mut integration_lint = None;
        if marked && !recipe.steps.is_empty() {
            integration_lint = compile::add_integration_lint(&mut recipe, platform, b)?;
            if let Some(lint) = &mut integration_lint {
                lint.cwd = package_dir.clone();
            }
        }
        let without = record["without"].as_str();
        let custom = purpose == "custom";
        for step in &mut recipe.steps {
            ensure!(clean(Path::new(&step.cwd)), "invalid working directory");
            step.cwd = crate::unit::path_in(&package_dir, &step.cwd);
            if whole.is_none() {
                step.paths = None;
            }
        }
        if recipe.steps.is_empty() && b["steps"].is_array() {
            return Err(InvalidSteps(crate::recipe::RecipeError::Invalid(
                "no requested step runs on this platform".into(),
            ))
            .into());
        }
        ensure!(
            main_plan.is_some() || !recipe.steps.is_empty(),
            "no build steps for platform"
        );
        // Checks read the whole candidate tree, including other units,
        // the root lock and every contract owner. Tree IDs also cover
        // merges of independent changes to the kit.
        let mut inputs = json!({"tree":tree,"left_out":left_out,"recipe":recipe_rev,
            "checks":judge.as_ref().map(|j| &j.identity),
            "kit":kit_tree});
        if let Some(lint) = &integration_lint {
            inputs["integration_lint"] = json!(lint);
        }
        // checks change judges the merge chain, even a member undone at the tip.
        if compiling {
            inputs["compile_only"] = json!({"planner":if kept_full {4} else {3},"base_sha":meta.base_sha,"quick_steps":b["compile_only"]["quick_steps"]});
        }
        if train {
            inputs["train"] = json!({"base":main, "tip":head});
        }
        // The stamp is an input too, so that no program without it, or with
        // another one, answers this build.
        let stamp = stamped(repo, purpose).then(|| version.clone());
        if let Some(commit) = &stamp {
            inputs["stamp"] = commit.clone().into();
        }
        // Other tests can need other steps of the same request.
        if !added.is_empty() {
            inputs["added_steps"] = json!(added);
        }
        // A marked step's result follows its exact comparison inputs, never
        // the tree alone. The driver decides the skip from the same options.
        if kept_full {
            planning.compile_only = false;
        }
        planning.judge = is_judge;
        if let Some(base) = driver::checks_proof_base(&recipe, &ws, &planning, meta.builder_job)
            .map_err(anyhow::Error::msg)?
        {
            inputs["checks_proof_base"] = base.into();
        }
        if let Some(c) = compare::comparison(&recipe, &ws, id) {
            inputs["compare"] = c;
        }
        if let Some(input) = whole.as_ref().and_then(|w| w.input.as_ref()) {
            inputs["plan"] = input.clone();
        }
        // Separate both work and admission even if only tests.toml defers a step.
        let left_for_train = purpose == "ready"
            && whole.as_ref().map_or_else(
                || recipe.steps.iter().any(|s| s.train_only()),
                |w| w.left_for_train,
            );
        if left_for_train {
            inputs["left_for"] = json!("train");
        }
        // It is of main, so the tree does not cover it: neither its tests nor its scripts.
        if let Some(plan) = &reviewed {
            inputs["reviewed"] = plan.tree.clone().into();
        }
        let lane = LaneFacts {
            label: self.cfg.host.clone(),
            platform: platform.to_string(),
            arch: self.arch.clone(),
            sdks: self.cfg.sdk.clone(),
            sdk_commits: self.exec.hgraph_inventory().unwrap_or_default(),
            executor: self.exec.kind().into(),
            toolchains: BTreeMap::from([("toolchain".into(), self.cfg.toolchain.clone())]),
            ..Default::default()
        };
        if purpose == "main" {
            inputs["main_run"] = id.into();
        }
        let work_key = Identity::of(b, &inputs, &recipe, &lane, without, &packed).key();
        if let Some(whole) = &whole {
            // A repository gate's producer must prove the comparison even when
            // it had no effect on step selection. Artifact reuse uses the work key above.
            whole.bind_proof(&mut inputs, meta.base_sha.as_deref(), id);
        }
        // The original producer must itself be a gate for this task and tip.
        // Outside the judge repository there is no local target check, so use the batch marker
        // to isolate admission without changing the artifact work key.
        if purpose == "gate"
            && b["full"] == true
            && !compiling
            && (train || (!is_judge && self.batch_tip(&ws.src, head)?))
        {
            inputs["train_gate"] = json!({
                "base":main, "tip":head, "checkout":sha,
                "pr":meta.issue, "issue":task_issue(record),
                "requester":b["requester"]
            });
        }
        let screen_batch = is_judge || ready_can_answer_full_gate(b);
        let ready_key = if purpose == "ready"
            && !left_for_train
            && (!is_judge || installed.is_some())
            && (!screen_batch || !self.batch_tip(&ws.src, head)?)
            && compare::ready_reusable(&recipe, &ws)
            && whole.as_ref().is_none_or(|w| w.compared.is_some())
            && self
                .exec
                .git(&ws.src, &["merge-base", "--is-ancestor", main, "HEAD"])
                .is_ok_and(|out| out.ok)
        {
            self.ready_key(b, main, &self.checks_choice(installed.as_ref(), programs))
        } else {
            None
        };
        let log_dir = self.logs(&ws, id, meta.issue.is_some())?;
        // A build that moved away and came back has the files of its former attempt there.
        if record["moved"].is_array() && log_dir.exists() {
            fs::remove_dir_all(&log_dir)?;
        }
        fs::create_dir_all(&log_dir)?;
        self.install(&log_dir, "unit", unit.as_bytes())?;
        if !pins.is_empty() {
            self.install(&log_dir, pins::LOG, pins::log(&pins).as_bytes())?;
        }
        let mut env = driver::build_env(id, &ws);
        if let Some(commit) = &stamp {
            env.push((driver::STAMP_ENV.into(), commit.clone()));
        }
        // An explicitly isolated run also bypasses shared build caches.
        if slot == SlotUse::Cold && meta.slot_reason.is_none() {
            env.push(("HGL_AI_BUILD_COLD".into(), "1".into()));
        }
        if custom {
            let against = self
                .cfg
                .root
                .join("artifacts")
                .join(field(record, "artifact_source")?);
            ensure!(against.is_dir(), "named build artifacts missing");
            let path = self.inputs(&ws, &against, [""])?;
            env.push(("HGL_AI_ARTIFACTS".into(), path));
        }
        let mut known = None;
        // Also without a built-in check: a step of the recipe can run the program (hgl-ai#8424).
        if let Some(judge) = judge {
            env.push((driver::known::CHECKS_ENV.into(), judge.path.clone()));
            if compiling {
                compile::add_quick_checks(&mut recipe, b, main)?;
            } else {
                add_checks(&mut recipe, purpose, main)?;
            }
            known = self.known_main(&ws, main, &tree, judge)?.map(Arc::new);
        }
        let mut only = planning.only.clone();
        if let Some(only) = &mut only {
            if planning.trigger != crate::build::Trigger::Manual {
                only.extend(
                    recipe
                        .steps
                        .iter()
                        .filter(|s| reserved_check(s))
                        .map(|s| s.name.clone()),
                );
            }
            recipe.plan(platform, Some(only)).map_err(InvalidSteps)?;
            recipe.steps.retain(|s| only.contains(&s.name));
        }
        let identity = Identity::of(b, &inputs, &recipe, &lane, without, &packed);
        ensure!(
            without.is_none_or(|n| n == "pack" || recipe.steps.iter().any(|s| s.name == n)),
            "unknown omitted step"
        );
        let serial_sdk_jobs = if self.admission.is_none() {
            let processors = self.processors();
            let rules = self.serial_jobs.read().unwrap();
            rules
                .set_jobs(&mut recipe, platform, &self.arch, processors)
                .map_err(anyhow::Error::msg)?;
            Some(rules.jobs.min(processors))
        } else {
            None
        };
        let cxx_active = cxx_active(
            purpose,
            !pins.is_empty(),
            current_recipe,
            without,
            only.as_deref(),
        );
        // The trials of hgl-ai#8244, in the place that a task keeps. What ships comes from
        // neither, and a reader of a shared gate has a folder that goes with it.
        let kept =
            !reader && !pooled(record) && (slot == SlotUse::Warm || meta.slot_reason.is_some());
        let (incremental, rust_seed_gib) = {
            let rules = self.operating.read();
            let gib = rules.rust_seed_gib.get(repo).copied().unwrap_or(0);
            (
                kept && rules.cargo_incremental.get(repo) == Some(&true),
                kept.then_some(gib),
            )
        };
        let opts = Options {
            incremental,
            rust_seed_gib,
            integration_lint,
            serial_sdk_jobs,
            left_out,
            without: without.map(str::to_owned),
            // Explicit steps are no implicit iteration; strict guards still need a base.
            only,
            plan: whole.as_ref().map(|w| w.steps.clone()),
            main: known,
            cxx_origin: Some(driver::CxxOrigin {
                url: self.cfg.git_urls.get(repo).cloned(),
                active: cxx_active,
            }),
            env,
            cargo: self.cargo_home(&ws)?,
            log_dir,
            package_dir: Some(package_dir),
            git_urls: self.cfg.git_urls.clone(),
            keep_going: b["keep_going"] == true,
            admission: (self.admission.as_ref())
                .map(|a| a.build().ranked(rank::of_record(record), repo).for_run(id)),
            measured_as: driver::peaks::scope(record),
            artifact_limit: self.artifact_limit.clone(),
            waits: self.cfg.waits.clone(),
            sdk_authority: self.sdk_authority(repo, unit, purpose),
            ..planning
        };
        Ok(Prepared {
            main_plan,
            main_tests,
            landed_resources,
            gate_plan,
            compile_archived,
            checked_base: main.to_owned(),
            work_key,
            ready_key,
            checkout: sha,
            tree,
            tree_key,
            ws,
            meta,
            recipe,
            opts,
            identity,
            version,
            stamp,
            files,
            kit,
            packed,
            whole,
            reviewed,
            dir,
        })
    }

    /// Whose installer pins may write the SDK cache (hgl-ai#3811). A build of main has its
    /// own. A proof of a whole repository has those of the recipe that `recipe activate`
    /// installed from main, never the change's.
    pub(super) fn sdk_authority(
        &self,
        repo: &str,
        unit: &str,
        purpose: &str,
    ) -> driver::SdkAuthority {
        if matches!(purpose, "artifact" | "release") {
            return driver::SdkAuthority::Current;
        }
        if !whole::planned(unit, purpose) {
            return Default::default();
        }
        fs::read_to_string(self.cfg.installed_recipes(repo).join(unit))
            .ok()
            .and_then(|text| Recipe::parse(&text).ok())
            .filter(|r| r.repo == repo && r.unit.as_deref() == Some(unit))
            .filter(|r| r.steps.iter().any(driver::needs_hgraph) && r.hgraph_repo().is_some())
            .map_or_else(Default::default, |r| driver::SdkAuthority::Active(r.into()))
    }

    pub(super) fn install(&self, dir: &Path, name: &str, data: &[u8]) -> Result<()> {
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(data)?;
        file.persist(dir.join(name))?;
        Ok(())
    }

    pub fn refresh_recipe(&self, repo: &str, unit: &str) -> Result<()> {
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        self.with_main(repo, |src, head| {
            self.landed_recipe(src, repo, unit, head, true).map(drop)
        })
    }

    pub(super) fn with_main<T>(
        &self,
        repo: &str,
        read: impl FnOnce(&str, &str) -> Result<T>,
    ) -> Result<T> {
        ensure!(hgl_ai_kit::hub::is_repo(repo), "invalid repository");
        // No build has this id. The marker keeps it until the checkout is free, also over
        // a restart.
        let id = crate::build::new_build_id();
        let (marker, _held) = self.hold_shell_marker(&id)?;
        let build = (|| -> Result<T> {
            let result = self.change_tree(
                "make",
                &format!("{}={repo}", self.cfg.host),
                json!({"user":{"kind":"build","build":id},"kind":"main","repo":repo}),
            )?;
            let dir = self.checkout_dir(&result)?;
            self.settle(&dir)?;
            let src = &format!("{dir}/src");
            self.fetch_main(src, repo, &Cancel::default())?;
            let head = self.git(src, &["rev-parse", "origin/main"])?;
            crate::check_head(&head)?;
            read(src, &head)
        })();
        if self.free_owned(&id)? {
            fs::remove_file(marker)?;
        }
        build
    }

    pub(super) fn landed_recipe(
        &self,
        src: &str,
        repo: &str,
        unit: &str,
        rev: &str,
        refresh: bool,
    ) -> Result<Recipe> {
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        let dir = self.dir_at(src, rev, unit)?;
        let file = if self.planned_by_main_with(repo, unit, dir.is_some())? {
            self.reviewed(src, repo, unit, rev, !refresh)?;
            format!("{}/recipe.toml", crate::unit::plan(repo, unit))
        } else {
            let dir = dir.unwrap_or_else(|| crate::unit::dir(unit));
            crate::unit::path_in(&dir, "recipe.toml")
        };
        let object = self.git(src, &["rev-parse", &format!("{rev}:{file}")])?;
        crate::check_head(&object)?;
        // By Git object, so units of one name in two repositories do not meet here.
        let dir = self.cfg.root.join("recipes").join(unit);
        let text = if !refresh && let Ok(text) = fs::read_to_string(dir.join(&object)) {
            text
        } else {
            let text = self.git(src, &["cat-file", "blob", &object])?;
            self.install(&dir, &object, text.as_bytes())?;
            text
        };
        self.placement_recipe(src, repo, unit, rev, refresh, &text)
    }

    /// Install metadata for every routing peer. Only the execution host
    /// checks the processor count when it prepares the selected recipe.
    pub(super) fn placement_recipe(
        &self,
        src: &str,
        repo: &str,
        unit: &str,
        rev: &str,
        refresh: bool,
        text: &str,
    ) -> Result<Recipe> {
        let r = Recipe::parse(text).map_err(crate::recipe::RecipeError::told)?;
        ensure!(r.unit.as_deref() == Some(unit), "recipe names another unit");
        // Its approvals to leave a step out count for the repository that it names.
        ensure!(r.repo == repo, "recipe names another repository");
        if refresh {
            let snapshot = self.cfg.root.join("placement").join(rev);
            crate::check_head(rev)?;
            if unit == "release" {
                let versions = self.package_versions(src, rev)?;
                self.install(&snapshot, "packages.json", &serde_json::to_vec(&versions)?)?;
            }
            self.install(&snapshot, unit, text.as_bytes())?;
            self.install(&self.cfg.installed_recipes(repo), unit, text.as_bytes())?;
        }
        Ok(r)
    }
}

/// Whether a build runs the unmodified active recipe of current `main` and may
/// contribute a C++ cache candidate (hgl-ai#5707). Proofs (`gate`, `ready`) and
/// main builds (`artifact`, `release`) run main's landed recipe; `iterate` and
/// `custom` run the checkout's own recipe. Moved `[[git]]` pins, a recipe that
/// differs from fetched `origin/main`, omitted steps (`without`), or explicit
/// step subsets (`only`) disqualify publication.
pub(crate) fn cxx_active(
    purpose: &str,
    pins_moved: bool,
    current_recipe: bool,
    without: Option<&str>,
    only: Option<&[String]>,
) -> bool {
    matches!(purpose, "artifact" | "release" | "gate" | "ready")
        && !pins_moved
        && current_recipe
        && without.is_none()
        && only.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_checks_pass_the_prepared_base_to_units() {
        let base = "a".repeat(40);
        for (purpose, expect_change) in [
            ("gate", true),
            ("ready", true),
            ("iterate", true),
            ("custom", true),
            ("artifact", false),
            ("release", false),
        ] {
            let mut recipe =
                Recipe::parse("repo = 'hgl-ai'\n[[step]]\nname = 'compile'\nrun = 'cargo build'\n")
                    .unwrap();
            add_checks(&mut recipe, purpose, &base).unwrap();
            let runs: Vec<_> = recipe
                .steps
                .iter()
                .map(|s| (s.name.as_str(), s.run_for(Platform::Linux).unwrap()))
                .collect();
            let mut expected = Vec::new();
            let change_cmd = format!("\"${}\" change --base {base}", driver::known::CHECKS_ENV);
            let contracts_cmd =
                format!("\"${}\" contracts --base {base}", driver::known::CHECKS_ENV);
            let units_cmd = format!("\"${}\" units --base {base}", driver::known::CHECKS_ENV);
            let literals_cmd = format!("\"${}\" literals", driver::known::CHECKS_ENV);
            if expect_change {
                expected.push(("checks-change", change_cmd.as_str()));
            }
            expected.push(("checks-contracts", contracts_cmd.as_str()));
            expected.push(("checks-units", units_cmd.as_str()));
            expected.push(("checks-literals", literals_cmd.as_str()));
            expected.push(("compile", "cargo build"));
            assert_eq!(runs, expected, "{purpose}");
        }
    }
}
