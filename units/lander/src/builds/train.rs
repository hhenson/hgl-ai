//! The work behind one unit and platform of a unit train (#6506). Forge proves the same
//! from the places in the mark (units/forge/src/receiver/train/work.rs). What it would
//! refuse is no pass here either: the gate would be spent on a push that cannot land.
use super::*;
use crate::{
    journal::TrainJobs,
    plan::{REPOSITORY, owns_gate},
};
use hgl_ai_kit::hub::Envelope;

/// Every record behind a build and its release verdict.
pub(super) struct Found {
    pub build: Work,
    pub run: Work,
    /// The build that a reused run tested, where that is another one.
    pub prior: Option<Work>,
}

/// Forge refuses an explicit null too.
fn absent(d: &Value, keys: &[&str]) -> bool {
    keys.iter().all(|k| d.get(*k).is_none())
}

fn same(a: &Value, b: &Value, keys: &[&str]) -> bool {
    keys.iter().all(|k| a[*k] == b[*k])
}

impl Want<'_> {
    /// A gate of exactly this tip on published main. The tree alone would let in Ready
    /// work, and the gate of a prefix whose later members change nothing.
    fn check_tip(&self, d: &Value) -> Result<()> {
        let t = &self.target;
        ensure!(
            d["purpose"] == "gate"
                && d["repo"] == t.repo
                && d["unit"] == self.unit
                && d["head"] == t.head
                && d["base_sha"] == t.main
                && d["tree"] == self.tree
                && d.get("checkout_sha").is_none_or(|sha| *sha == t.head)
                && platform(d) == self.platform
                && absent(d, &["without", "replaced", "superseded_by"])
                && d["packed"].as_array().is_none_or(Vec::is_empty),
            "{} is no gate of this train's tip",
            string(&d["id"])
        );
        Ok(())
    }

    fn check_train_build(&self, d: &Value) -> Result<()> {
        self.check_tip(d)?;
        let (t, id) = (&self.target, string(&d["id"]));
        let request = &d["asked"]["request"];
        let (about, job) = (&request["env"]["about"], &request["body"]);
        ensure!(
            about["pr"] == t.pr
                && about["issue"].as_u64().unwrap_or(t.pr) == t.issue
                && job["requester"] == "lander",
            "{id} was asked for by another gate"
        );
        let stamped: Envelope = serde_json::from_value(request["env"].clone())
            .with_context(|| format!("{id} has an invalid request envelope"))?;
        ensure!(
            stamped.check().is_ok() && job.get("host").is_none_or(|host| *host == d["host"]),
            "{id} was not built as its request asked"
        );
        // Without a full request the builder of `repository` can leave out steps by path.
        ensure!(
            job["full"] == true && d["test"]["release"] == true && !repository::left_out_by_path(d),
            "{id} does not cover the whole gate"
        );
        ensure!(
            if self.unit == REPOSITORY {
                d["compared"] == t.main && d["test_plan"].is_array()
            } else {
                absent(d, &["compared", "test_plan"])
            },
            "{id} has the plan of another target"
        );
        Ok(())
    }

    fn check_train_run(&self, d: &Value, build: &Value) -> Result<()> {
        self.check_tip(d)?;
        ensure!(
            d["full"] == true
                && d["tests"]["failed"] == 0
                && d["builder"] == build["host"]
                && d["test_plan"] == build["test_plan"]
                && (self.unit == REPOSITORY || absent(d, &["compared", "test_plan"])),
            "{} is no full release run of its build",
            string(&d["id"])
        );
        Ok(())
    }

    /// `jobs`: what the saved gate sent, every retry included. A producer can come from an
    /// earlier gate of the same tip, as after a restart. The statement itself cannot.
    /// Gives the build that each event behind the tests names.
    pub(super) fn check_train(
        &self,
        jobs: &TrainJobs,
        [built, tested]: [&Message; 2],
        f: &Found,
    ) -> Result<BTreeMap<String, String>> {
        let (t, record) = (&self.target, &f.build.record);
        let request = string(&record["asked"]["request"]["env"]["id"]);
        ensure!(
            jobs.get(request).is_some_and(|job| {
                let pair = (self.unit, self.platform);
                // The builder's own retry of that request has another id.
                job.target() == pair
                    && (record["id"] == job.build || record["automatic_retry"] == true)
                    && owns_gate(record, t.repo, t.head, t.main, pair, &job.build, request)
            }),
            "gate request of another train"
        );
        self.check_train_build(record)?;
        if f.build.original["id"] != record["id"] {
            self.check_train_build(&f.build.original)?;
        }
        // The judge already checked that the prior build has the same producer.
        if let Some(prior) = &f.prior
            && prior.record["id"] != f.build.original["id"]
        {
            self.check_train_build(&prior.record)?;
        }
        for work in [Some(&f.build), f.prior.as_ref()].into_iter().flatten() {
            same_inputs(work, &["work_key"])?;
        }
        let source = f.prior.as_ref().unwrap_or(&f.build);
        self.check_train_run(&f.run.record, record)?;
        if f.run.original["id"] != f.run.record["id"] || f.prior.is_some() {
            self.check_train_run(&f.run.original, &source.record)?;
        }
        same_inputs(&f.run, &[])?;
        ensure!(
            f.prior.is_some() || f.run.original["asked"]["event"]["id"] == built.env.id,
            "the reused tests had another build event"
        );
        ensure!(
            absent(&tested.body, &["test_plan"]),
            "a verdict states no plan"
        );
        // The shared judge leaves these to the documents.
        for (event, doc) in [(built, record), (tested, &f.run.record)] {
            self.check_tip(&event.body)?;
            ensure!(
                same(&event.body, doc, &["checkout_sha", "test"]),
                "event differs from record"
            );
        }
        let mut triggers = BTreeMap::new();
        let producer = (f.run.original["id"] != f.run.record["id"]).then_some(&f.run.original);
        for run in std::iter::once(&f.run.record).chain(producer) {
            let event = &run["asked"]["event"];
            let [id, build] = ["id", "build"].map(|k| string(&event[k]).to_owned());
            one_build(&mut triggers, id, build)?;
        }
        Ok(triggers)
    }
}

/// An event of the builder is about one build, wherever a test names it.
pub(crate) fn one_build(
    triggers: &mut BTreeMap<String, String>,
    event: String,
    build: String,
) -> Result<()> {
    let prior = triggers.entry(event).or_insert_with(|| build.clone());
    ensure!(*prior == build, "one event names different builds");
    Ok(())
}

/// A restatement names the inputs that it shares with its producer. `more`: what it has to
/// state beside its fingerprint.
fn same_inputs(work: &Work, more: &[&str]) -> Result<()> {
    let (record, original) = (&work.record, &work.original);
    let stated = |k: &&str| !string(&record[*k]).is_empty();
    ensure!(
        absent(record, &["reused"])
            || (stated(&"fingerprint")
                && more.iter().all(stated)
                && same(
                    record,
                    original,
                    &["fingerprint", "work_key", "compared", "test_plan"]
                )),
        "different work under reuse"
    );
    Ok(())
}
