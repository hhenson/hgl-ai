//! hgl-ai#4140: a gate or Ready build has the pins of the commit that it builds, and the
//! rest of the recipe from main.
use super::*;
use crate::lane::Prepared;

const COMPILER: &str = "hgl-compiler";
/// Passes only with the compiler that the case needs.
const RUN: &str = r#"test "$(git --git-dir="$HGL_AI_GIT_COMPILER" show pinned:version)" = "$(cat cases/needs)" && echo built"#;

struct Pins {
    place: tempfile::TempDir,
    site: Site,
    origin: std::path::PathBuf,
    /// Two commits of the compiler's main, and one of a branch.
    old: String,
    new: String,
    side: String,
}

fn pin(name: &str, repo: &str, rev: &str) -> String {
    format!("[[git]]\nname='{name}'\nrepo='{repo}'\nrev='{rev}'\n")
}

fn recipe(pins: &str) -> String {
    format!(
        "repo='{STD}'\nunit='repository'\nenv={{MODE='main'}}\n{pins}\
         [[step]]\nname='pins'\nneeds=['git:compiler']\nrun='''{RUN}'''\n"
    )
}

impl Pins {
    /// Main pins the old compiler and has a case for it.
    async fn new() -> Self {
        let place = tempfile::tempdir().unwrap();
        let compiler = place.path().join(COMPILER);
        write(&compiler, "version", "old\n");
        git(&compiler, &["init", "-q", "-b", "main"]);
        let old = commit(&compiler, "old");
        git(&compiler, &["switch", "-qc", "side"]);
        write(&compiler, "version", "side\n");
        let side = commit(&compiler, "side");
        git(&compiler, &["switch", "-q", "main"]);
        write(&compiler, "version", "new\n");
        let new = commit(&compiler, "new");

        let (memory, _) = fleet();
        let mut site = Site::new(&memory, LINUX).await;
        let mut cfg = site.worker.lane.cfg.clone();
        cfg.git_urls = [(COMPILER.to_owned(), compiler.display().to_string())].into();
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.exec = site.worker.lane.exec.clone();
        lane.arch = site.worker.lane.arch.clone();
        site.worker = Worker::new(lane);
        site.allow_tests(STD);

        let origin = place.path().join(STD);
        let steps = "[[step]]\nname='unit'\nrun='true'\n";
        let tests = format!("repo='{STD}'\nunit='repository'\n{steps}");
        write(&origin, "tests.toml", &tests);
        write(
            &origin,
            "recipe.toml",
            &recipe(&pin("compiler", COMPILER, &old)),
        );
        write(&origin, "cases/needs", "old\n");
        git(&origin, &["init", "-q", "-b", "main"]);
        commit(&origin, "first");
        Self {
            place,
            site,
            origin,
            old,
            new,
            side,
        }
    }

    /// A commit of the branch `topic` from main, which stays checked out.
    fn change(&self, files: &[(&str, &str)]) -> String {
        git(&self.origin, &["switch", "-qC", "topic", "main"]);
        for (path, text) in files {
            write(&self.origin, path, text);
        }
        let head = commit(&self.origin, "change");
        git(&self.origin, &["switch", "-q", "main"]);
        head
    }

    /// A change that pins `rev` and has the case for `version`.
    fn raise(&self, rev: &str, version: &str) -> String {
        let recipe = recipe(&pin("compiler", COMPILER, rev));
        self.change(&[("recipe.toml", &recipe), ("cases/needs", version)])
    }

    fn asked(&self, purpose: &str, id: &str, head: &str) -> Value {
        let key = format!("{LINUX}={STD}=12");
        if purpose == "gate" {
            let base = git(&self.origin, &["rev-parse", "main"]);
            git(&self.origin, &["switch", "-qC", "merged", "main"]);
            let merge = ["merge", "-q", "--no-ff", "-m", "gate", head];
            git(&self.origin, &merge);
            let merged = git(&self.origin, &["rev-parse", "HEAD"]);
            git(&self.origin, &["switch", "-q", "main"]);
            self.site.give(&self.origin, STD, &key, &merged);
            return json!({"request":gate(STD, id, head, &base).to_json()});
        }
        self.site.give(&self.origin, STD, &key, head);
        let mut b = ask(STD, id, head);
        b["purpose"] = purpose.into();
        json!({"request":{"body":b}})
    }

    async fn build(&self, purpose: &str, id: &str, head: &str) -> Value {
        self.site.build(self.asked(purpose, id, head)).await
    }

    /// What a build of it would run, without the run.
    fn prepare(&self, purpose: &str, head: &str) -> Prepared {
        let worker = &self.site.worker;
        let asked = self.asked(purpose, FIRST, head);
        let row = worker.initial(self.site.h.as_ref(), FIRST, asked);
        let job = worker.lane.prepare(&row, &[], &Default::default());
        assert!(worker.lane.free_owned(FIRST).unwrap());
        job.unwrap()
    }

    fn log(&self, row: &Value) -> Option<String> {
        let id = field(row, "id").unwrap();
        let dir = self.site.worker.lane.log_dir(id).unwrap();
        fs::read_to_string(dir.join(crate::lane::pins::LOG)).ok()
    }
}

#[tokio::test]
async fn a_raised_pin_is_built_with_the_case_that_needs_it() {
    let repo = Pins::new().await;
    let head = repo.raise(&repo.new, "new\n");
    let row = repo.build("gate", FIRST, &head).await;
    assert_eq!(row["status"], "pass", "{row}");
    let (old, new) = (&repo.old, &repo.new);
    assert_eq!(
        repo.log(&row).unwrap(),
        format!("compiler ({COMPILER}): main has {old}, this build uses {new}\n")
    );
    // The step has the name of the other log, and keeps its own.
    let dir = repo.site.worker.lane.log_dir(FIRST).unwrap();
    assert_eq!(fs::read_to_string(dir.join("pins.log")).unwrap(), "built\n");
    // The record names the recipe that ran, which is the one that lands.
    let landed = recipe(&pin("compiler", COMPILER, new));
    let landed = crate::Recipe::parse(&landed).unwrap();
    let rev = crate::lane::digest(&serde_json::to_vec(&landed).unwrap());
    assert_eq!(row["recipe_rev"], rev);
}

#[tokio::test]
async fn all_but_the_rev_stays_mains() {
    let repo = Pins::new().await;
    let (old, new) = (&repo.old, &repo.new);
    let main = pin("compiler", COMPILER, old) + &pin("core", CORE, old);
    write(&repo.origin, "recipe.toml", &recipe(&main));
    commit(&repo.origin, "two pins");
    let main = crate::Recipe::parse(&recipe(&main)).unwrap();
    let source = format!(
        "[[source]]\nname='date'\nurl='https://archive.example/date.tar'\nsha256='{}'\n",
        "a".repeat(64)
    );
    let raised = pin("compiler", COMPILER, new);
    let edited = recipe(&(source + &raised + "cargo=true\n" + &pin("more", CORE, new)))
        .replace("MODE='main'", "MODE='own'")
        .replace("needs=['git:compiler']", "paths=['none']")
        .replace(RUN, "true");
    let elsewhere = recipe(&pin("compiler", CORE, new)).replace("git:compiler", "tool:git");
    for (own, rev) in [(edited, new), (elsewhere, old)] {
        let head = repo.change(&[("recipe.toml", &own)]);
        for purpose in ["gate", "ready"] {
            let job = repo.prepare(purpose, &head);
            let mut want = main.clone();
            want.git_dependencies[0].rev = rev.clone();
            assert_eq!(job.recipe.git_dependencies, want.git_dependencies);
            assert_eq!(
                (&job.recipe.env, &job.recipe.sources),
                (&want.env, &want.sources)
            );
            let [step] = &job.recipe.steps[..] else {
                panic!("{:?}", job.recipe.steps);
            };
            let landed = &want.steps[0];
            assert_eq!(
                (&step.run, &step.needs, &step.paths),
                (&landed.run, &landed.needs, &landed.paths)
            );
        }
    }
}

#[tokio::test]
async fn a_proof_needs_a_pin_that_has_landed_and_an_iteration_does_not() {
    let repo = Pins::new().await;
    let head = repo.raise(&repo.side, "side\n");
    let why = format!(
        "Git dependency compiler: {} is not in the history of main of {COMPILER}",
        repo.side
    );
    for (purpose, id) in [("gate", FIRST), ("ready", SECOND)] {
        let row = repo.build(purpose, id, &head).await;
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["reason"], why);
        assert!(row["taking_tree"].is_null());
    }
    let row = repo.build("iterate", THIRD, &head).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert!(
        repo.log(&row)
            .unwrap()
            .ends_with(&format!("{}\n", repo.side))
    );
}

#[tokio::test]
async fn a_failed_fetch_is_not_told_as_a_pin_that_has_not_landed() {
    let repo = Pins::new().await;
    let head = repo.raise(&repo.new, "new\n");
    let compiler = repo.place.path().join(COMPILER);
    fs::rename(&compiler, repo.place.path().join("away")).unwrap();
    let row = repo.build("gate", FIRST, &head).await;
    assert_eq!(row["status"], "not-run", "{row}");
    let why = format!("Git dependency compiler: cannot fetch main of {COMPILER}");
    assert_eq!(row["reason"], why);
}

/// The other repository hangs: Git waits for its HEAD, which nobody writes.
#[tokio::test]
async fn a_cancel_ends_the_fetch_of_a_pinned_repository() {
    let repo = Pins::new().await;
    let dir = |name: &str| {
        let dir = repo.place.path().canonicalize().unwrap().join(name);
        fs::create_dir(&dir).unwrap();
        dir
    };
    let (mirror, hung) = (dir("mirror"), dir("hung"));
    git(&mirror, &["init", "-q", "--bare"]);
    for name in ["objects", "refs"] {
        fs::create_dir(hung.join(name)).unwrap();
    }
    let head = hung.join("HEAD");
    let made = std::process::Command::new("mkfifo").arg(&head).status();
    assert!(made.unwrap().success());
    let refspec = "+refs/heads/main:refs/heads/main";
    let args = ["fetch", "--quiet", "--", hung.to_str().unwrap(), refspec];
    let exec = repo.site.worker.lane.exec.clone();
    let cancel = Cancel::default();
    let open = || fs::File::options().read(true).write(true).open(&head);
    let fetched = std::thread::scope(|s| {
        let fetch = s.spawn(|| {
            let fetched = exec.git_until(mirror.to_str().unwrap(), &args, &cancel);
            // A fetch that never read it must not leave the test waiting.
            (fetched, open())
        });
        // Opens once Git reads it.
        let write = fs::File::options().write(true).open(&head).unwrap();
        cancel.cancel();
        // Only now can a fetch that nobody ended go on, and say that this is no repository.
        drop(write);
        fetch.join().unwrap().0
    });
    let stopped = crate::exec::HostError::Failed("Git stopped".into());
    assert_eq!(fetched.err(), Some(stopped));
}

#[tokio::test]
async fn a_branch_from_before_a_raise_is_gated_with_mains_pin() {
    let repo = Pins::new().await;
    let head = repo.change(&[("README.md", "change\n")]);
    let raised = recipe(&pin("compiler", COMPILER, &repo.new));
    write(&repo.origin, "recipe.toml", &raised);
    write(&repo.origin, "cases/needs", "new\n");
    commit(&repo.origin, "raise");
    let row = repo.build("gate", FIRST, &head).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(repo.log(&row), None);
    // Ready builds the head alone, whose older pin main of the compiler still holds.
    let row = repo.build("ready", SECOND, &head).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert!(
        repo.log(&row)
            .unwrap()
            .ends_with(&format!("{}\n", repo.old))
    );
    // A change can also take the raise back.
    let head = repo.raise(&repo.old, "old\n");
    let row = repo.build("gate", THIRD, &head).await;
    assert_eq!(row["status"], "pass", "{row}");
}

#[tokio::test]
async fn gate_and_ready_on_active_recipe_authorize_cxx_cache_candidates() {
    let mut repo = Pins::new().await;
    let mut cfg = repo.site.worker.lane.cfg.clone();
    let url = repo.origin.display().to_string();
    cfg.git_urls.insert(STD.to_owned(), url.clone());
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = repo.site.worker.lane.exec.clone();
    lane.arch = repo.site.worker.lane.arch.clone();
    repo.site.worker = Worker::new(lane);

    let ordinary = repo.change(&[("README.md", "change\n")]);
    for (purpose, active) in [("gate", true), ("ready", true), ("iterate", false)] {
        let job = repo.prepare(purpose, &ordinary);
        let origin = job.opts.cxx_origin.as_ref().expect("configured origin");
        assert_eq!(origin.url.as_ref(), Some(&url));
        assert_eq!(origin.active, active, "{purpose}");
    }

    // A moved [[git]] pin alters the recipe from main's landed one.
    let raised = repo.raise(&repo.new, "new\n");
    for purpose in ["gate", "ready"] {
        let job = repo.prepare(purpose, &raised);
        assert!(
            !job.opts.cxx_origin.as_ref().unwrap().active,
            "{purpose} with moved pin"
        );
    }

    // An omitted step (`without`) also disqualifies candidate publication.
    let worker = &repo.site.worker;
    let asked = repo.asked("gate", FIRST, &ordinary);
    let mut row = worker.initial(repo.site.h.as_ref(), FIRST, asked);
    row["without"] = "pins".into();
    let lane = &worker.lane;
    let job = lane.prepare(&row, &[], &Default::default()).unwrap();
    assert!(lane.free_owned(FIRST).unwrap());
    assert!(!job.opts.cxx_origin.as_ref().unwrap().active);

    // Prepare a queued gate merged on base A before main advances.
    let base_a = git(&repo.origin, &["rev-parse", "main"]);
    git(&repo.origin, &["switch", "-qC", "queued", "main"]);
    git(
        &repo.origin,
        &["merge", "-q", "--no-ff", "-m", "gate", &ordinary],
    );
    let merged_on_a = git(&repo.origin, &["rev-parse", "HEAD"]);
    git(&repo.origin, &["switch", "-q", "main"]);

    // Main advances without changing recipe.toml: the queued gate still matches.
    write(&repo.origin, "notes.txt", "main moved\n");
    commit(&repo.origin, "docs on main");
    let key = format!("{LINUX}={STD}=12");
    repo.site.give(&repo.origin, STD, &key, &merged_on_a);
    let req = json!({"request":gate(STD, FIRST, &ordinary, &base_a).to_json()});
    let row = repo.site.worker.initial(repo.site.h.as_ref(), FIRST, req);
    let job = repo
        .site
        .worker
        .lane
        .prepare(&row, &[], &Default::default())
        .unwrap();
    assert!(repo.site.worker.lane.free_owned(FIRST).unwrap());
    assert!(job.opts.cxx_origin.as_ref().unwrap().active);

    // Main changes recipe.toml: both the queued gate on base A and a historical
    // artifact build of A are no longer on the current active recipe.
    let changed = recipe(&pin("compiler", COMPILER, &repo.old));
    let changed = changed.replace("MODE='main'", "MODE='b'");
    write(&repo.origin, "recipe.toml", &changed);
    commit(&repo.origin, "change recipe on main");
    repo.site.give(&repo.origin, STD, &key, &merged_on_a);
    let req = json!({"request":gate(STD, FIRST, &ordinary, &base_a).to_json()});
    let row = repo.site.worker.initial(repo.site.h.as_ref(), FIRST, req);
    let job = repo
        .site
        .worker
        .lane
        .prepare(&row, &[], &Default::default())
        .unwrap();
    assert!(repo.site.worker.lane.free_owned(FIRST).unwrap());
    assert!(!job.opts.cxx_origin.as_ref().unwrap().active);

    let main_key = format!("{LINUX}={STD}={}", crate::lane::FIRST_POOL_TREE);
    repo.site.give(&repo.origin, STD, &main_key, &base_a);
    let mut body = ask(STD, FIRST, &base_a);
    body["purpose"] = "artifact".into();
    let req = json!({"request":{"body":body}});
    let row = repo.site.worker.initial(repo.site.h.as_ref(), FIRST, req);
    let job = repo
        .site
        .worker
        .lane
        .prepare(&row, &[], &Default::default())
        .unwrap();
    assert!(repo.site.worker.lane.free_owned(FIRST).unwrap());
    assert!(!job.opts.cxx_origin.as_ref().unwrap().active);
}
