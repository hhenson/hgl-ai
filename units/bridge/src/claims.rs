//! The claims on trees that turns of this host left (hgl-ai#5032).
//!
//! Roles takes a task's tree for a turn and frees it at the turn's end. A turn that
//! the bridge's stop cut short frees nothing, and tree clears a claim for its own user
//! alone. So the start frees it: first that of each turn that a seat's document still
//! names, with the tree kept from all work until tree has answered, as the round end of
//! that turn runs under another id. Then that of each turn in the first listing of the
//! trees that does not run here: no document may name it any more.
use super::*;
use accounts::Adaptor;
use std::io::Write as _;

/// A claim that is still not freed after so many tries waits for the next start.
const TRIES: u32 = 10;

pub(super) struct Claim {
    key: String,
    /// The turns that may have it: a round end alone can be cut short too.
    users: Vec<Value>,
    tries: u32,
    /// Nothing starts in the tree meanwhile.
    holds: bool,
}

pub(super) enum Freed {
    /// None of its turns has the tree.
    Yes,
    /// Another user has it, or a command of tree is at it.
    InUse,
    Failed(String),
}

pub(super) enum Step {
    /// The rows of the first listing.
    Listed(Vec<Value>),
    Freed(Claim, Freed),
}

#[derive(Default)]
pub(super) struct Claims {
    /// None only where no loop serves (tests).
    tree: Option<Arc<dyn Adaptor>>,
    shown: tuning::Shown,
    listed: Option<oneshot::Receiver<Vec<Value>>>,
    frees: tokio::task::JoinSet<(Claim, Freed)>,
    /// Tried again at the next beat.
    waiting: Vec<Claim>,
    /// The tree of each claim that holds one.
    held: Vec<String>,
}

impl Claims {
    pub fn new(
        opts: &Options,
        shown: &tuning::Shown,
        listed: oneshot::Receiver<Vec<Value>>,
    ) -> Self {
        Self {
            tree: Some(ways::tree(opts)),
            shown: shown.clone(),
            listed: Some(listed),
            ..Default::default()
        }
    }

    /// The trees in which nothing may start yet.
    pub fn held(&self) -> impl Iterator<Item = &String> {
        self.held.iter()
    }

    fn end(&mut self, bus: &Bus, key: &str, users: Vec<Value>) {
        if self.tree.is_none() {
            return;
        }
        self.held.push(key.to_owned());
        let claim = Claim {
            key: key.to_owned(),
            users,
            tries: 0,
            holds: true,
        };
        self.free(bus, claim);
    }

    fn free(&mut self, bus: &Bus, claim: Claim) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let (bus, limit) = (bus.clone(), self.shown.tuning().tree_limit_s);
        self.frees.spawn(async move {
            let clock = bus.hub.clock();
            let until = clock.now() + chrono::Duration::seconds(limit.into());
            let freed = tokio::select! {
                biased;
                freed = free(&bus, &*tree, &claim) => {
                    freed.unwrap_or_else(|error| Freed::Failed(format!("{error:#}")))
                }
                () = clock.until(until) => Freed::Failed(format!("no result in {limit} s")),
            };
            (claim, freed)
        });
    }

    /// The next thing to act on. It can be dropped and asked again.
    pub async fn next(&mut self) -> Result<Step> {
        let Self { listed, frees, .. } = self;
        loop {
            let first = async {
                match listed.as_mut() {
                    Some(rows) => rows.await.ok(),
                    None => futures::future::pending().await,
                }
            };
            tokio::select! {
                Some(freed) = frees.join_next() => {
                    let (claim, freed) = freed?;
                    return Ok(Step::Freed(claim, freed));
                }
                rows = first => {
                    *listed = None;
                    if let Some(rows) = rows {
                        return Ok(Step::Listed(rows));
                    }
                }
            }
        }
    }

    fn settle(&mut self, mut claim: Claim, freed: Freed) {
        let why = match freed {
            Freed::Yes => return self.release(&mut claim),
            Freed::InUse => "it is in use".to_owned(),
            // Without tree no turn runs there, and each says so itself.
            Freed::Failed(why) => {
                self.release(&mut claim);
                why
            }
        };
        claim.tries += 1;
        let key = &claim.key;
        if claim.tries < TRIES {
            tracing::warn!("the claim of a turn cut short on {key} is freed later: {why}");
            self.waiting.push(claim);
        } else {
            tracing::warn!("the claim of a turn cut short on {key} is not freed: {why}");
            self.release(&mut claim);
        }
    }

    fn release(&mut self, claim: &mut Claim) {
        if std::mem::take(&mut claim.holds)
            && let Some(at) = self.held.iter().position(|key| *key == claim.key)
        {
            self.held.swap_remove(at);
        }
    }

    /// At a beat: try again what is not freed yet.
    pub fn again(&mut self, bus: &Bus) {
        for claim in std::mem::take(&mut self.waiting) {
            self.free(bus, claim);
        }
    }
}

/// `hgl-ai tree free` for each turn that may have the tree.
async fn free(bus: &Bus, tree: &dyn Adaptor, claim: &Claim) -> Result<Freed> {
    let key = &claim.key;
    let mut last = Freed::Yes;
    for user in &claim.users {
        let request = json!({"key":key,"user":user});
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(request.to_string().as_bytes())?;
        let path = file.path().to_str().context("no path for the request")?;
        let said = tree.ask(&["free", "--request", path, "--json"]).await;
        let said = said.map_err(|fault| anyhow::anyhow!("tree free {}", fault.why))?;
        if said.exit != 0 && said.result["code"] == "in-use" {
            last = Freed::InUse;
            continue;
        }
        // Its words can name a path: only the code goes on.
        let code = said.result["code"].as_str().unwrap_or("no code");
        ensure!(said.exit == 0, "tree free failed: {code}");
        let record = json!({"args":["--request","free.json","--json"],"request":request,
            "exit":0,"result":said.result});
        bus.check("cmd.tree.free.v1", &record)
            .context("tree free gave an invalid answer")?;
        ensure!(
            said.result["key"] == key.as_str(),
            "tree free answered for another tree"
        );
        // Freed now, or nobody has it.
        return Ok(Freed::Yes);
    }
    Ok(last)
}

/// The tree and the users of the turn that the seat's document `value` names, where it
/// is this host's.
fn cut(value: &Value, host: &str) -> Option<(String, Vec<Value>)> {
    let turn = value.get("turn")?;
    if bindings::host(value) != Some(host) {
        return None;
    }
    let seat: kit::hub::Seat = serde_json::from_value(value["seat"].clone()).ok()?;
    let key = seat::tree(&seat, host).or_else(|| seat::task_tree(&seat::task(&seat), host))?;
    // The newest first: a round end alone runs under an id of its own.
    let ids = [&turn["first"]["id"], &turn["id"]];
    let ids = ids.into_iter().filter(|id| id.is_string());
    let users = ids.map(|id| json!({"kind":"turn","seat":seat,"turn":id}));
    Some((key, users.collect()))
}

impl Bridge {
    /// Before any recovery, which takes the turn out of its document. A document that
    /// cannot be read now is left to the listing.
    pub(super) async fn free_cut(&mut self) -> Result<()> {
        for key in self.bus.hub.doc_keys(seat::SEATS).await? {
            if !seat::is_bound(seat::name_of(&key)) {
                continue;
            }
            match self.bus.hub.doc_get(&key).await {
                Ok(Some(doc)) => {
                    if let Some((tree, users)) = cut(&doc.value, &self.opts.host) {
                        self.claims.end(&self.bus, &tree, users);
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!("the claim of {key} is looked up later: {error}"),
            }
        }
        Ok(())
    }

    pub(super) fn claim_step(&mut self, step: Step) {
        let rows = match step {
            Step::Freed(claim, freed) => return self.claims.settle(claim, freed),
            Step::Listed(rows) => rows,
        };
        // A turn is noted here before its command starts, so before it has a tree.
        let bound = self.bound.values().filter_map(|b| b.running.as_ref());
        let seats = self.seats.values().flat_map(|seat| {
            let ends = seat.ends.values().map(|(run, _)| run);
            seat.running.iter().chain(ends)
        });
        let running: std::collections::BTreeSet<_> =
            bound.chain(seats).map(|run| run.job.clone()).collect();
        for row in rows {
            let (Some(key), user) = (row["key"].as_str(), &row["user"]) else {
                continue;
            };
            if user["kind"] == "turn"
                && user["turn"]
                    .as_str()
                    .is_some_and(|id| !running.contains(id))
            {
                self.claims.end(&self.bus, key, vec![user.clone()]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUT: &str = "20261224T220800Z-host-a-impl-demo-12-1-1";
    const ALONE: &str = "20261224T220900Z-host-a-impl-demo-12-1-2";

    #[test]
    fn a_cut_turn_is_named_as_roles_named_it_to_tree() {
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let mut doc = json!({"seat":seat,"bindings":[{"number":1,"host":"host-a"}]});
        assert!(cut(&doc, "host-a").is_none(), "no turn");
        doc["turn"] = json!({"id":CUT});
        let user = |id: &str| json!({"kind":"turn","seat":seat,"turn":id});
        let (key, users) = cut(&doc, "host-a").unwrap();
        assert_eq!(key, "host-a=demo=12");
        assert_eq!(users, [user(CUT)]);
        doc["turn"]["first"] = json!({"id":ALONE});
        assert_eq!(cut(&doc, "host-a").unwrap().1, [user(ALONE), user(CUT)]);
        assert!(cut(&doc, "host-b").is_none(), "another host's");
    }

    #[test]
    fn a_tree_is_held_while_it_is_in_use_and_not_for_ever() {
        let key = "host-a=demo=12";
        let claim = |tries| Claim {
            key: key.into(),
            users: Vec::new(),
            tries,
            holds: true,
        };
        let mut claims = Claims {
            held: vec![key.into(), key.into()],
            ..Default::default()
        };
        claims.settle(claim(0), Freed::InUse);
        assert_eq!((claims.held.len(), claims.waiting.len()), (2, 1));
        // Each claim lets go of its own hold alone.
        claims.settle(claim(0), Freed::Yes);
        assert_eq!((claims.held.len(), claims.waiting.len()), (1, 1));
        claims.settle(claim(TRIES - 1), Freed::InUse);
        assert_eq!((claims.held.len(), claims.waiting.len()), (0, 1));
        // A tree that does not work holds nothing, and is asked again.
        claims.held.push(key.into());
        claims.settle(claim(0), Freed::Failed("cannot run".into()));
        assert_eq!((claims.held.len(), claims.waiting.len()), (0, 2));
        assert!(!claims.waiting[1].holds);
    }
}
