use super::*;

/// One member as last staged. Only the order survives a restack.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct Admission {
    pub request: String,
    pub visit: String,
    pub after: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<(Time, u64)>,
    pub staged: Staged,
    /// Earlier PRs in this train that touched a path of this member.
    pub overlaps: Vec<u64>,
    /// For v4, the member's own gate followed by the other targets of a wide gate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<GateUnit>,
    /// Only a deferred root recipe edit has this. Count landed trains,
    /// once in the same write that settles the push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_wait: Option<u32>,
}

/// The admitted asks that remained open when the last train landed.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrainWait {
    #[serde(with = "hgl_ai_kit::clock::compact")]
    pub(super) since: Time,
    pub(super) requests: BTreeSet<String>,
}

/// The active gate of one repository, as shown by land status.
#[derive(Debug, Serialize)]
pub struct TrainStatus {
    pub repo: String,
    pub members: Vec<u64>,
    pub refused_attempts: u64,
    /// Why it waits for a person under `figures.red_builds`. The JSON of one that does not
    /// wait has no such field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<Held>,
}

/// What `figures.red_builds` holds back, and the command that goes on.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub spent: usize,
    pub next: usize,
    pub figure: u32,
    pub command: String,
}

impl Held {
    pub(crate) fn new(spent: usize, next: usize, figure: u32) -> Self {
        let enough = spent + next.max(1);
        Self {
            spent,
            next,
            figure,
            command: format!("hgl-ai rules set lander.figures.red_builds {enough} --reason TEXT"),
        }
    }
}

impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} extra builds, the next step takes {} more, and figures.red_builds is {}. To go \
             on: {}",
            self.spent, self.next, self.figure, self.command
        )
    }
}

/// Once recorded, this prefix owns the gate even as the queue grows.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrainGate {
    pub members: Vec<Admission>,
    /// Repository-only trains keep their original wire shape and request digest.
    /// Empty for unit trains, whose targets belong to each admission.
    pub platforms: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<Search>,
    /// A new admission or discarded search starts a distinct set of requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<String>,
    /// Members left, and the probe under way is also the next step of the rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<SentAs>,
}

/// What the requests of a kept probe were made of. Their IDs follow from it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct SentAs {
    pub request: String,
    pub after: u64,
}

/// Prefix lengths. The first incompatible member lies after `good` and
/// within `bad`. Keep its failed work even when the next probe passes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Search {
    pub good: usize,
    pub bad: usize,
    pub failure: crate::plan::TrainFailure,
    /// All failed siblings at the upper bound and every record behind
    /// the last passing probe. Both bounds must still hold to narrow.
    pub siblings: Vec<crate::plan::TrainFailure>,
    pub passed: BTreeMap<String, u64>,
}

/// What a red train has cost on this main beyond the first gate of each group: probes, repeats,
/// and one for each member that went back without a probe.
/// It begins with the first repeat or refusal and stays until main moves, so that neither a
/// member set aside nor a restart begins the count anew.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Red {
    pub main: String,
    /// Without those of the gate of now.
    pub builds: usize,
    /// The gate of now is a probe, or is of the same members again. So its first builds are
    /// extra too.
    /// An earlier lander saved this as `charged`: see [Red::saved].
    #[serde(default, rename = "repeat")]
    pub charged: bool,
    /// The requests of the last gate and of those that wait beside it.
    #[serde(default)]
    pub members: BTreeSet<String>,
    /// The kept compiles from before the gate of now. They are no work of its own, also where
    /// its members still use them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub older: BTreeSet<String>,
}

/// The builds that one gate can have cost.
pub(crate) struct Cost<'a> {
    pub(super) jobs: &'a TrainJobs,
    /// How many requests of each unit and platform a builder may have worked on.
    pub(super) taken: BTreeMap<(&'a str, &'a str), usize>,
    pub(crate) charged: bool,
}

/// Written before sending a request. Its owner and deadline still matter
/// if the last PR (which routed the job) is withdrawn or the reply is lost.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrainJob {
    /// Only legacy repository jobs omit the unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub build: String,
    pub platform: String,
    pub until: Time,
}

pub(crate) type TrainJobs = BTreeMap<String, TrainJob>;

impl Journal {
    pub(crate) fn train(&self) -> &[Admission] {
        &self.kept.train
    }

    pub(crate) fn train_refusals(&self) -> u64 {
        self.kept.train_refusals
    }

    pub(crate) fn train_wait(&self) -> Option<&TrainWait> {
        self.kept.train_wait.as_ref()
    }

    pub(crate) fn train_gate(&self) -> Option<&TrainGate> {
        self.kept.train_gate.as_ref()
    }

    pub(crate) fn train_place(&self) -> bool {
        self.kept.train_place
    }

    pub(crate) async fn set_train_place(&mut self, reserved: bool) -> Result<()> {
        if self.kept.train_place == reserved {
            return Ok(());
        }
        let mut kept = self.kept.clone();
        kept.train_place = reserved;
        self.save(kept).await
    }

    pub(crate) fn train_answers(&self) -> &crate::plan::Asked {
        &self.kept.train_answers
    }

    pub(crate) fn train_spent(&self) -> (usize, bool) {
        self.kept.spent()
    }

    pub(crate) fn train_held(&self) -> Option<&Held> {
        self.kept.train_held.as_ref()
    }

    pub(crate) async fn save_train_held(&mut self, held: Option<Held>) -> Result<()> {
        let held = held.filter(|_| self.kept.train_gate.is_some());
        if self.kept.train_held == held {
            return Ok(());
        }
        let mut kept = self.kept.clone();
        kept.train_held = held;
        self.save(kept).await
    }

    pub(crate) fn train_jobs(&self) -> &TrainJobs {
        &self.kept.train_jobs
    }

    pub(crate) async fn sending_train(
        &mut self,
        gate: &TrainGate,
        requests: &[Draft],
        until: Time,
    ) -> Result<()> {
        ensure!(
            self.train_gate() == Some(gate) && self.train().starts_with(&gate.members),
            "train changed before its gate"
        );
        let mut kept = self.kept.clone();
        for request in requests {
            let id = request.id.as_ref().context("missing train request ID")?;
            let build = request.body["id"]
                .as_str()
                .context("missing train build ID")?;
            let platform = crate::builds::platform(&request.body);
            let unit = request.body["unit"]
                .as_str()
                .context("missing train unit")?;
            ensure!(
                gate.unit_train() || unit == crate::plan::REPOSITORY,
                "unexpected train unit"
            );
            kept.train_jobs.insert(
                id.clone(),
                TrainJob {
                    unit: gate.unit_train().then(|| unit.to_owned()),
                    build: build.into(),
                    platform,
                    until,
                },
            );
        }
        gate.check_jobs(&kept.train_jobs)?;
        self.save(kept).await
    }

    /// The pause arrived during the send fence. Still under the slot
    /// lock, before any request left, restore even prior retry deadlines.
    pub(crate) async fn unsent_train(&mut self, gate: &TrainGate, jobs: TrainJobs) -> Result<()> {
        ensure!(self.train_gate() == Some(gate), "train changed before send");
        let mut kept = self.kept.clone();
        kept.train_jobs = jobs;
        self.save(kept).await
    }

    pub(crate) async fn save_train_answers(
        &mut self,
        gate: &TrainGate,
        replies: crate::plan::Asked,
    ) -> Result<()> {
        ensure!(
            self.train_gate() == Some(gate),
            "train changed during gate requests"
        );
        let mut kept = self.kept.clone();
        kept.train_answers.extend(replies);
        self.save(kept).await
    }

    pub(crate) async fn save_train(
        &mut self,
        train: Vec<Admission>,
        gate: Option<TrainGate>,
        reviews: ReviewWait,
    ) -> Result<()> {
        if self.kept.train == train
            && self.kept.train_gate == gate
            && self.kept.review_wait == reviews
        {
            return Ok(());
        }
        let mut kept = self.kept.clone();
        kept.train = train;
        kept.review_wait = reviews;
        if kept.train_gate != gate {
            match gate {
                Some(next) if next.keeps_work_of(kept.train_gate.as_ref())? => {
                    kept.carry_gate(next);
                }
                gate => kept.replace_gate(gate),
            }
        }
        self.save(kept).await
    }
}
