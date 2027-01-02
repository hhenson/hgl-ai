use super::*;
use hgl_ai_kit::hub::memory::MemoryHub;

const HOST: &str = "[lander]\nlanding='LANDING'\nfull_name='acme/{repo}'\n\
    hub={url='nats://hub',credential='seed'}\n\
    forge={url='https://forge/{repo}'}\nmirror={url='https://second/{repo}'}\n";
const TRAIN: &str = "train_repositories=['demo']\n";
const AHEAD: &str = "train_repositories=['demo']\n[lander.compile_ahead.demo]\nat_once=1\n";

/// The service's file with these defaults, beside landing settings of one target.
fn live(defaults: &str) -> Result<(tempfile::TempDir, Live)> {
    let dir = tempfile::tempdir()?;
    let landing = dir.path().join("landing.toml");
    std::fs::write(
        &landing,
        "[landing]\noverriders=[]\n[github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n",
    )?;
    let host = HOST.replace("LANDING", landing.to_str().context("a path")?);
    let file = dir.path().join("host.toml");
    std::fs::write(&file, format!("{host}{defaults}"))?;
    let live = Live::open(&file)?;
    Ok((dir, live))
}

fn plans(kept: Option<Fault>, group: Option<Fault>) -> Result<Plans, String> {
    let key = ("repository".to_owned(), "linux-x86_64".to_owned());
    Ok([(key, Faults { kept, group })].into())
}

fn unread() -> Result<Plans, String> {
    Err("the forge is away".into())
}

fn answer(
    defaults: &str,
    request: &Value,
    plans: impl Fn(&str) -> Result<Plans, String>,
) -> Result<Value> {
    let (_dir, live) = live(defaults)?;
    let (host, _) = live.captured();
    let edit = Edit {
        current: &request["body"]["current"],
        proposed: &request["body"]["proposed"],
        host: &host,
    };
    let scope = edit.scope()?;
    let rows: Vec<_> = scope
        .iter()
        .map(|repo| edit.compare(repo, &plans(repo)))
        .collect();
    let value = json!({"scope": scope, "repositories": rows});
    let body = Reply::value(value.clone()).body("check");
    assert!(schema::accepts("check-rules-answer.v1", &body), "{body}");
    Ok(value)
}

/// The published answer says no cause where it could not read a plan.
fn without_cause(mut value: Value) -> Value {
    for row in value["repositories"].as_array_mut().unwrap() {
        for why in row["unavailable"].as_array_mut().unwrap() {
            let text = why.as_str().unwrap();
            *why = json!(text.strip_suffix(": the forge is away").unwrap());
        }
    }
    value
}

/// A published example of a contract of the lander.
macro_rules! example {
    ($contract:literal, $name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../../../contracts/lander/",
            $contract,
            ".examples/ok/",
            $name,
            ".json"
        )))?
    };
}

/// Play one pair of the published examples.
macro_rules! plays {
    ($name:literal, $defaults:expr, $plans:expr) => {
        let request = example!("req.lander.check-rules.v1", $name);
        let body = &request["body"];
        assert!(schema::accepts("req.lander.check-rules.v1", body));
        let value = without_cause(answer($defaults, &request, $plans)?);
        let expected = example!("check-rules-answer.v1", $name);
        assert_eq!(value, expected["value"], "{}", $name);
    };
}

#[test]
fn each_published_request_gets_its_published_answer() -> Result<()> {
    let good = |_: &str| plans(None, None);
    let no_suites = |_: &str| plans(Some(Fault::NoSuites), None);
    plays!("compile", TRAIN, good);
    plays!("empty-scope", TRAIN, good);
    let judged = format!("{TRAIN}judge_repository='demo'\n");
    plays!("full-ahead", &judged, no_suites);
    plays!("held-ahead", "", no_suites);
    plays!("inherit", AHEAD, no_suites);
    plays!("off", AHEAD, |_| unread());
    plays!("restore-full", TRAIN, good);
    plays!("train-membership", "group_proof={demo='compile'}\n", good);
    let both =
        "train_repositories=['demo','tools']\ngroup_proof={demo='compile',tools='compile'}\n";
    plays!("flow", both, |repo| match repo {
        "demo" => plans(None, None),
        _ => unread(),
    });
    Ok(())
}

fn edit(current: Value, proposed: Value) -> Value {
    json!({"body":{"current":current,"proposed":proposed}})
}

#[test]
fn a_flow_change_looks_at_each_repository_that_compiles_on_either_side() -> Result<()> {
    let land = |repo: Value| json!([{"id":"x","when":{"repo":repo},"steps":{"land":{}}}]);
    // `late` has only a default of the service, and is outside its train list.
    let defaults = "train_repositories=['demo']\ngroup_proof={late='compile',full='full'}\n";
    let request = edit(
        json!({"lander":{"group_proof":{"demo":"compile","off":"full"}},"flow":land(json!(["demo"]))}),
        json!({"lander":{"group_proof":{"demo":"compile","off":"full"}},"flow":land(json!(["la*"]))}),
    );
    let value = answer(defaults, &request, |_| plans(None, None))?;
    assert_eq!(value["scope"], json!(["demo", "late"]));
    let (demo, late) = (&value["repositories"][0], &value["repositories"][1]);
    let conflict = "group_proof compile conflicts with land in flow row x";
    assert_eq!(demo["resolved"], json!([conflict]));
    assert_eq!(demo["introduced"], json!([]));
    assert_eq!(late["introduced"], json!([format!("Inherited {conflict}")]));
    let member = "Inherited group_proof compile requires train membership";
    assert_eq!(late["existing"], json!([member]));
    // The same fault through another row is no new one.
    let other = json!([{"id":"y","steps":{"land":{}}}]);
    let request = edit(
        json!({"lander":{"group_proof":{"demo":"compile"}},"flow":land(json!(["demo"]))}),
        json!({"lander":{"group_proof":{"demo":"compile"}},"flow":other}),
    );
    let value = answer(TRAIN, &request, |_| plans(None, None))?;
    let now = "group_proof compile conflicts with land in flow row y";
    assert_eq!(value["repositories"][0]["existing"], json!([now]));
    assert_eq!(value["repositories"][0]["introduced"], json!([]));
    Ok(())
}

#[test]
fn every_fault_of_a_mode_is_told_beside_the_others() -> Result<()> {
    let bad = || Some(Fault::Invalid("no step compiles".into()));
    let two = |_: &str| {
        let key = |unit: &str| (unit.to_owned(), "linux-x86_64".to_owned());
        let (kept, group) = (bad(), bad());
        Ok([
            (key("one"), Faults { kept, group }),
            (key("two"), Faults::default()),
        ]
        .into())
    };
    let flow = json!([{"id":"all","steps":{"land":{}}}]);
    let request = edit(
        json!({"flow":flow}),
        json!({"flow":flow,"lander":{"group_proof":{"demo":"compile"}}}),
    );
    let value = answer("", &request, two)?;
    assert_eq!(
        value["repositories"][0]["introduced"],
        json!([
            "group_proof compile requires train membership",
            "group_proof compile conflicts with land in flow row all",
            "group_proof compile needs a valid compile plan in the landed recipe: \
             no step compiles (one on linux-x86_64)",
        ])
    );
    // What needs no plan is told too where none could be read.
    let value = without_cause(answer("", &request, |_| unread())?);
    let row = &value["repositories"][0];
    assert_eq!(row["introduced"].as_array().unwrap().len(), 2);
    assert_eq!(
        row["unavailable"],
        json!(["Cannot read the landed plan for group_proof compile"])
    );
    Ok(())
}

#[test]
fn a_target_with_unknown_platforms_hides_no_fault_of_another() -> Result<()> {
    let file = json!({"github":{"gate":{"demo":{"units":{
        "one":{"verdicts":["linux-x86_64"]},
        "two":{"verdicts":["linux-x86_64"],"left_out":["macos-arm64"]},
    }}}}});
    let (found, unknown) = targets(&file, "demo")?;
    assert_eq!(
        found,
        ["one", "two"].map(|unit| (unit.to_owned(), vec!["linux-x86_64".to_owned()]))
    );
    let empty = json!({"github":{"gate":{"demo":{"units":{"one":{"verdicts":[]}}}}}});
    let (found, empty_unknown) = targets(&empty, "demo")?;
    assert!(found.is_empty());
    assert!(empty_unknown.contains_key(&("one".to_owned(), String::new())));
    // `one` has a good plan. The omission hides no fault of the other platform of `two`.
    let kept = Some(Fault::NoSuites);
    let key = |unit: &str| (unit.to_owned(), "linux-x86_64".to_owned());
    let all = |_: &str| {
        let mut all = unknown.clone();
        let kept = kept.clone();
        all.insert(key("one"), Faults::default());
        all.insert(
            key("two"),
            Faults {
                kept,
                ..Faults::default()
            },
        );
        Ok(all)
    };
    let request = edit(
        json!({"lander":{"group_proof":{"demo":"compile"}}}),
        json!({"lander":{"group_proof":{"demo":"full"}}}),
    );
    let value = answer(AHEAD, &request, all)?;
    let row = &value["repositories"][0];
    assert_eq!(
        row["introduced"],
        json!([
            "Inherited compile_ahead with full proof needs a test executable producer \
             in the landed plan (two on linux-x86_64)"
        ])
    );
    let why = "unproved platform omission for macos-arm64";
    assert_eq!(
        row["unavailable"],
        json!([
            format!(
                "Cannot read the landed plan for the inherited compile_ahead entry (two): {why}"
            ),
            format!("Cannot read the landed plan for the current group_proof compile (two): {why}"),
        ])
    );
    Ok(())
}

#[test]
fn the_checks_of_compiling_ahead_are_compared_apart() -> Result<()> {
    let entry = |checks: bool| {
        json!({"lander":{"compile_ahead":{"demo":{
            "at_once":1,"length":2,"keep_seconds":60,"timeout_seconds":60,"checks":checks,
        }}}})
    };
    let plans = |kept: Option<Fault>| move |_: &str| plans(kept.clone(), None);
    let why = "compile_ahead with checks requires [lander].judge_repository";
    let suites =
        "compile_ahead with full proof needs a test executable producer in the landed plan";
    let on = edit(entry(false), entry(true));
    // Even with a clean landed plan (including all four `checks-*` steps), a non-judge
    // repository cannot enable `checks = true`.
    let row = &answer(TRAIN, &on, plans(None))?["repositories"][0];
    assert_eq!(row["introduced"], json!([why]));
    let row = &answer(TRAIN, &on, plans(Some(Fault::NoSuites)))?["repositories"][0];
    assert_eq!(row["existing"], json!([suites]));
    assert_eq!(row["introduced"], json!([why]));
    let off = edit(entry(true), entry(false));
    let row = &answer(TRAIN, &off, plans(None))?["repositories"][0];
    assert_eq!(row["resolved"], json!([why]));
    assert_eq!(row["introduced"], json!([]));
    // By the service's own entry.
    let host = "train_repositories=['demo']\n[lander.compile_ahead.demo]\nchecks=true\n";
    let removed = edit(entry(false), json!({}));
    let row = &answer(host, &removed, plans(None))?["repositories"][0];
    assert_eq!(row["introduced"], json!([format!("Inherited {why}")]));
    // The configured judge repository allows `checks = true`.
    let judged = format!("{TRAIN}judge_repository='demo'\n");
    let row = &answer(&judged, &on, plans(None))?["repositories"][0];
    assert_eq!(row["introduced"], json!([]));
    // Unread plans still report the known checks fault once, alongside the single unread entry.
    let unknown = |_: &str| {
        let key = ("demo".to_owned(), String::new());
        Ok([(key, Faults::default().unread("no platforms"))].into())
    };
    let row = &answer(TRAIN, &on, unknown)?["repositories"][0];
    assert_eq!(row["introduced"], json!([why]));
    assert_eq!(row["unavailable"].as_array().unwrap().len(), 1, "{row}");
    Ok(())
}

/// It has no remotes to give, so a plan can never be read.
struct NoSite;

#[async_trait]
impl Site for NoSite {
    async fn remotes(&self, _: &str, _: &Settings, _: Option<&Remotes>) -> Result<Option<Remotes>> {
        anyhow::bail!("the forge is away")
    }
}

fn message(request: &Value) -> Result<Message> {
    let bytes = serde_json::to_vec(request)?;
    Message::decode(&bytes, Place::new("REQ", 3)).map_err(anyhow::Error::msg)
}

#[tokio::test(start_paused = true)]
async fn the_service_answers_and_leaves_nothing_behind() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let own = Arc::new(hub.connect("lander"));
    let (dir, live) = live(AHEAD)?;
    let lander = Lander::open(own.clone(), Box::new(NoSite), live).await?;
    let ctx = Ctx {
        unit: "lander".into(),
        hub: own,
    };
    let front = Front(lander.clone());
    let before = hub.stored().len();
    let off = fixture!("lander/req.lander.check-rules.v1.examples/ok/off");
    // A deadline that the scripted clock does not reach.
    let reply = front.request(&ctx, &message(&off)?).await;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let value = without_cause(reply.value.context("no value")?);
    let expected = fixture!("lander/check-rules-answer.v1.examples/ok/off");
    assert_eq!(value, expected["value"]);

    let mut foreign = off.clone();
    foreign["env"]["sender"] = json!("coordinator");
    let mut name = off.clone();
    name["body"]["proposed"] = json!({"lander":{"group_proof":{"a/b":"full"}}});
    for bad in [
        foreign,
        name,
        fixture!("lander/req.lander.check-rules.v1.examples/bad/missing-current"),
        fixture!("lander/req.lander.check-rules.v1.examples/bad/missing-proposed"),
        fixture!("lander/req.lander.check-rules.v1.examples/bad/null-lander"),
        fixture!("lander/req.lander.check-rules.v1.examples/bad/current-compile-ahead-null"),
        fixture!("lander/req.lander.check-rules.v1.examples/bad/flow-not-a-list"),
        fixture!("lander/req.lander.check-rules.v1.examples/bad/land-without-needs"),
        fixture!("lander/req.lander.check-rules.v1.examples/bad/proposed-group-proof-unknown"),
    ] {
        let reply = front.request(&ctx, &message(&bad)?).await;
        assert_eq!(reply.state, Said::Refused, "{bad}");
        let body = reply.body("check");
        assert!(schema::accepts("check-rules-answer.v1", &body), "{body}");
    }
    // Without the landing settings nothing is known of any repository.
    std::fs::remove_file(dir.path().join("landing.toml"))?;
    let reply = front.request(&ctx, &message(&off)?).await;
    assert_eq!(reply.state, Said::Refused);
    lander.stopping.store(true, Ordering::Relaxed);
    let reply = front.request(&ctx, &message(&off)?).await;
    assert_eq!(reply.reason.as_deref(), Some("this lander is stopping"));

    assert_eq!(hub.stored().len(), before);
    assert!(lander.repos.lock().unwrap().is_empty());
    assert!(lander.leases.lock().unwrap().is_empty());
    Ok(())
}
