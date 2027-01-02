//! Wrong-branch Ready refusals (`evt.forge.refused.v1` with `expected_branch`) and
//! `doc.forge.branch.v1` validation for no-model mend turns (`cmd.roles.turn.v5`, hgl-ai#8869).
use super::*;
use bindings::list;
use kit::hub::{Seat, is_head, is_id, is_repo, key_token};

pub(super) const REFUSED: &str = "evt.forge.refused";
pub(super) const BRANCH_DOC: &str = "doc.forge.branch.";
pub(super) const DURABLE: &str = "refused-ready";

/// A valid non-main task branch name, matching forge and roles.
// new-copy: exception: independent unit without kit change; matches forge branch_ok
pub(super) fn branch_ok(branch: &str) -> bool {
    let valid_part = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && !s.ends_with(".lock")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    !branch.is_empty()
        && branch != "main"
        && branch.len() <= 255
        && !branch.starts_with('-')
        && !branch.starts_with("refs/")
        && !branch.contains("..")
        && !branch.ends_with('.')
        && branch.split('/').all(valid_part)
}

/// The implementor worker targeted by a mendable `evt.forge.refused.v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub seat: Seat,
    pub key: String,
    pub refusal_id: String,
    pub ready_id: String,
    pub expected_branch: String,
    pub repo: String,
    pub issue: u64,
    pub head: String,
    pub pr: Option<u64>,
}

/// Inputs for a `cmd.roles.turn.v5` `request.mend` turn.
#[derive(Debug, Clone)]
pub(super) struct Order {
    pub ready: Message,
    pub refusal: Message,
    pub branch: Value,
}

/// Outcome of validating a wrong-branch Ready refusal against the hub.
#[derive(Debug)]
pub(super) enum Prepared {
    /// Validated against the refused Ready and `doc.forge.branch.v1`.
    Ready(Box<Order>),
    /// A mend for this refusal is already active or awaiting publication of its end.
    Pending(Value),
    /// Permanently inapplicable (not mendable, already published, missing or mismatched records).
    Drop(&'static str),
}

fn valid_pr(pr: Option<u64>, issue: u64) -> Option<Option<u64>> {
    match pr {
        None => Some(None),
        Some(n) if n > 0 && n != issue => Some(Some(n)),
        Some(_) => None,
    }
}

fn prs_agree(a: Option<u64>, b: Option<u64>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}

/// Identify the implementor worker of a mendable wrong-branch Ready refusal.
/// Returns `None` for any refusal without a valid `expected_branch` (or with `cause != "branch"`,
/// `to != "worker"`, `expected_branch == "main"`, non-`forge` sender, or bad `about`).
pub(super) fn target(bus: &Bus, msg: &Message) -> Option<Target> {
    if msg.env.kind != REFUSED
        || msg.env.v != 1
        || msg.env.sender != "forge"
        || !is_id(&msg.env.id)
        || bus.check("evt.forge.refused.v1", &msg.body).is_err()
    {
        return None;
    }
    let expected_branch = msg.body.get("expected_branch")?.as_str()?;
    if msg.body["cause"] != "branch" || msg.body["to"] != "worker" || !branch_ok(expected_branch) {
        return None;
    }
    let ready_id = msg.body["ready"].as_str().filter(|s| is_id(s))?;
    let about = msg.env.about.as_ref()?;
    let repo = about.repo.as_deref().filter(|r| is_repo(r))?;
    let issue = about.issue.filter(|&i| i > 0)?;
    let head = about.head.as_deref().filter(|h| is_head(h))?;
    let pr = valid_pr(about.pr, issue)?;
    let seat = Seat::Worker {
        role: "impl".into(),
        repo: repo.to_owned(),
        issue,
    };
    let key = seat::key(&seat).ok()?;
    Some(Target {
        seat,
        key,
        refusal_id: msg.env.id.clone(),
        ready_id: ready_id.to_owned(),
        expected_branch: expected_branch.to_owned(),
        repo: repo.to_owned(),
        issue,
        head: head.to_owned(),
        pr,
    })
}

/// Whether the seat document already published the end of a mend for `refusal_id`.
pub(super) fn settled(seat: &Value, refusal_id: &Value) -> bool {
    list(seat, "turns")
        .iter()
        .any(|t| t["body"]["mend"] == *refusal_id && t["published"] == true)
}

/// The turn id of a mend for `refusal_id` that is still active or has an unpublished end.
pub(super) fn pending_turn(seat: &Value, refusal_id: &Value) -> Option<Value> {
    if seat["turn"]["mend"] == *refusal_id {
        return seat["turn"].get("id").cloned();
    }
    list(seat, "turns")
        .iter()
        .find(|t| t["body"]["mend"] == *refusal_id && t["published"] != true)
        .and_then(|t| t["body"].get("id").cloned())
}

/// Whether the seat document already runs or finished a mend for `refusal_id`.
pub(super) fn handled(seat: &Value, refusal_id: &Value) -> bool {
    seat["turn"]["mend"] == *refusal_id
        || list(seat, "turns")
            .iter()
            .any(|t| t["body"]["mend"] == *refusal_id)
}

/// Fetch and cross-check the refused Ready and `doc.forge.branch.v1` before starting a mend.
/// Transient hub errors propagate as `Err`; definitive mismatches return `Prepared::Drop`.
pub(super) async fn prepare(bus: &Bus, seat: &Value, refusal: &Message) -> Result<Prepared> {
    let Some(t) = target(bus, refusal) else {
        return Ok(Prepared::Drop("not a mendable refusal"));
    };
    if seat["seat"] != json!(t.seat) {
        return Ok(Prepared::Drop("refusal names another worker"));
    }
    if ways::over(seat) {
        return Ok(Prepared::Drop("task is over"));
    }
    let refusal_id = json!(t.refusal_id);
    if settled(seat, &refusal_id) {
        return Ok(Prepared::Drop("refusal already mended"));
    }
    if let Some(turn_id) = pending_turn(seat, &refusal_id) {
        return Ok(Prepared::Pending(turn_id));
    }
    if handled(seat, &refusal_id) {
        return Ok(Prepared::Drop("refusal already mended"));
    }
    let Some(ready) = bus.hub.fetch(&t.ready_id).await? else {
        return Ok(Prepared::Drop("refused Ready is no longer retained"));
    };
    if ready.env.kind != ways::MADE
        || ready.env.v != 1
        || bus.check("evt.roles.ready.v1", &ready.body).is_err()
        || ready.env.from_seat().as_ref() != Some(&t.seat)
    {
        return Ok(Prepared::Drop("refused Ready does not match worker"));
    }
    let Some(ready_about) = ready.env.about.as_ref() else {
        return Ok(Prepared::Drop("refused Ready has no about"));
    };
    let Some(ready_pr) = valid_pr(ready_about.pr, t.issue) else {
        return Ok(Prepared::Drop("refused Ready has invalid pr"));
    };
    if ready_about.repo.as_deref() != Some(t.repo.as_str())
        || ready_about.issue != Some(t.issue)
        || ready_about.head.as_deref() != Some(t.head.as_str())
        || !prs_agree(ready_pr, t.pr)
    {
        return Ok(Prepared::Drop("refused Ready disagrees with refusal"));
    }
    if ready.body.get("ready_authors").is_some()
        || !ready.body["text"].as_str().is_some_and(|s| !s.is_empty())
    {
        return Ok(Prepared::Drop("refused Ready body is not mendable"));
    }
    let Some(ready_branch) = ready.body["branch"]
        .as_str()
        .filter(|b| !b.is_empty() && b.len() <= 255)
    else {
        return Ok(Prepared::Drop("refused Ready has no branch"));
    };
    if ready_branch == t.expected_branch {
        return Ok(Prepared::Drop(
            "refused Ready already names expected branch",
        ));
    }
    let token = key_token(&t.repo).map_err(anyhow::Error::msg)?;
    let key = format!("{BRANCH_DOC}{token}.{}", t.issue);
    let Some(branch_doc) = bus.hub.doc_get(&key).await? else {
        return Ok(Prepared::Drop("doc.forge.branch is missing"));
    };
    if bus.check("doc.forge.branch.v1", &branch_doc.value).is_err() {
        return Ok(Prepared::Drop("doc.forge.branch breaks its contract"));
    }
    let want_life = bindings::task_life(seat).unwrap_or(0);
    let branch_pr = match branch_doc.value.get("pr") {
        None => None,
        Some(v) => match valid_pr(v.as_u64(), t.issue) {
            Some(Some(n)) => Some(n),
            _ => return Ok(Prepared::Drop("doc.forge.branch has invalid pr")),
        },
    };
    if branch_doc.value["repo"] != t.repo
        || branch_doc.value["issue"] != t.issue
        || branch_doc.value["branch"] != t.expected_branch
        || branch_doc.value["life"] != want_life
        || !prs_agree(branch_pr, t.pr)
        || !prs_agree(branch_pr, ready_pr)
    {
        return Ok(Prepared::Drop(
            "doc.forge.branch does not match task or refusal",
        ));
    }
    Ok(Prepared::Ready(Box::new(Order {
        ready,
        refusal: refusal.clone(),
        branch: branch_doc.value,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::testing::player::Player;

    fn example(path: &str) -> Value {
        let full = format!("../../contracts/{path}");
        serde_json::from_str(&std::fs::read_to_string(full).unwrap()).unwrap()
    }

    fn decode(v: &Value) -> Message {
        Message::decode(
            &serde_json::to_vec(v).unwrap(),
            kit::Place::new("events", 1),
        )
        .unwrap()
    }

    #[test]
    fn target_accepts_only_valid_expected_branch_refusals() {
        let bus = Bus::test_bus();
        let ok = decode(&example(
            "forge/evt.forge.refused.v1.examples/ok/wrong-branch-for-the-service-to-mend.json",
        ));
        let t = target(&bus, &ok).unwrap();
        assert_eq!(t.key, "worker.impl.demo.12");
        assert_eq!(t.refusal_id, "refused-8865-7c1e");
        assert_eq!(t.ready_id, "ready-8865-7c1e");
        assert_eq!(t.expected_branch, "v3/q12-task");
        assert_eq!(t.pr, Some(40));

        // Refusals without expected_branch or with main / operator / wrong cause are ignored.
        for path in [
            "forge/evt.forge.refused.v1.examples/ok/outside-to-the-worker.json",
            "forge/evt.forge.refused.v1.examples/ok/unbound-to-the-operator.json",
            "forge/evt.forge.refused.v1.examples/reader-bad/expected-branch-for-main.json",
        ] {
            let msg = decode(&example(path));
            assert!(target(&bus, &msg).is_none(), "{path}");
        }

        let mut foreign = example(
            "forge/evt.forge.refused.v1.examples/ok/wrong-branch-for-the-service-to-mend.json",
        );
        foreign["env"]["sender"] = json!("bridge.host-a");
        assert!(target(&bus, &decode(&foreign)).is_none());

        let mut wrong_cause = example(
            "forge/evt.forge.refused.v1.examples/ok/wrong-branch-for-the-service-to-mend.json",
        );
        wrong_cause["body"]["cause"] = json!("moved");
        assert!(target(&bus, &decode(&wrong_cause)).is_none());

        let mut main_branch = example(
            "forge/evt.forge.refused.v1.examples/ok/wrong-branch-for-the-service-to-mend.json",
        );
        main_branch["body"]["expected_branch"] = json!("main");
        assert!(target(&bus, &decode(&main_branch)).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn prepare_validates_ready_branch_doc_life_and_deduplication() {
        let paths = [PathBuf::from("../../contracts")];
        let p = Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::open(&paths).unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let v5 = example("roles/cmd.roles.turn.v5.examples/ok/mend-wrong-branch-ready.json");
        let mend = &v5["request"]["mend"];
        let mut ready_v = mend["ready"].clone();
        ready_v["env"]["role"] = json!("implementor");
        let ready = decode(&ready_v);
        let refusal = decode(&mend["refusal"]);
        let branch = mend["branch"].clone();

        let seat_value = |life: Option<u64>| {
            let mut binding = json!({"number":1,"host":"host-a","account":"claude-a","model":"m"});
            if let Some(life) = life {
                binding["life"] = json!(life);
            }
            json!({
                "seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},
                "repo":"demo","issue":12,
                "bindings":[binding],
                "turns":[]
            })
        };

        // Missing Ready -> Drop.
        assert!(matches!(
            prepare(&bus, &seat_value(Some(120345)), &refusal)
                .await
                .unwrap(),
            Prepared::Drop(_)
        ));

        // Publish the refused Ready on the hub.
        let bridge_hub = p.connect("bridge.host-a");
        let ready_draft = seat::stamp(
            Draft::new("evt.roles.ready", ready.body.clone())
                .id(&ready.env.id)
                .about(ready.env.about.clone().unwrap()),
            "worker.impl.demo.12",
            "implementor",
            None,
        )
        .unwrap();
        bridge_hub.publish(ready_draft).await.unwrap();

        // Missing doc.forge.branch -> Drop.
        assert!(matches!(
            prepare(&bus, &seat_value(Some(120345)), &refusal)
                .await
                .unwrap(),
            Prepared::Drop(_)
        ));

        // Write doc.forge.branch.demo.12.
        let forge = p.connect("forge");
        let rev = forge
            .doc_create("doc.forge.branch.demo.12", branch.clone())
            .await
            .unwrap();

        // Life mismatch (first life 0 vs doc life 120345) -> Drop.
        assert!(matches!(
            prepare(&bus, &seat_value(None), &refusal).await.unwrap(),
            Prepared::Drop(_)
        ));

        // Matching life -> Ready.
        let Prepared::Ready(order) = prepare(&bus, &seat_value(Some(120345)), &refusal)
            .await
            .unwrap()
        else {
            panic!("expected Ready");
        };
        assert_eq!(order.branch, branch);
        assert_eq!(order.ready.env.id, "ready-8865-7c1e");

        // Unpublished end in turns -> Pending (must wait for publication before acking).
        let mut unpublished = seat_value(Some(120345));
        unpublished["turns"] = json!([
            {"id":"e1","body":{"id":"turn-mend-1","mend":"refused-8865-7c1e"},"published":false}
        ]);
        assert!(!settled(&unpublished, &json!("refused-8865-7c1e")));
        assert_eq!(
            pending_turn(&unpublished, &json!("refused-8865-7c1e")),
            Some(json!("turn-mend-1"))
        );
        assert!(matches!(
            prepare(&bus, &unpublished, &refusal).await.unwrap(),
            Prepared::Pending(id) if id == "turn-mend-1"
        ));

        // Published end in turns -> Drop.
        let mut already = seat_value(Some(120345));
        already["turns"] = json!([
            {"id":"e1","body":{"id":"turn-mend-1","mend":"refused-8865-7c1e"},"published":true}
        ]);
        assert!(settled(&already, &json!("refused-8865-7c1e")));
        assert_eq!(pending_turn(&already, &json!("refused-8865-7c1e")), None);
        assert!(matches!(
            prepare(&bus, &already, &refusal).await.unwrap(),
            Prepared::Drop(_)
        ));

        // Branch doc changed to another branch -> Drop.
        let mut other_branch = branch;
        other_branch["branch"] = json!("v3/q12-other");
        forge
            .doc_update("doc.forge.branch.demo.12", other_branch, rev)
            .await
            .unwrap();
        assert!(matches!(
            prepare(&bus, &seat_value(Some(120345)), &refusal)
                .await
                .unwrap(),
            Prepared::Drop(_)
        ));
    }
}
