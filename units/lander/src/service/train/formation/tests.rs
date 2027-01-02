use super::*;
use crate::tier::MemberPaths;

fn paths(path: &str) -> MemberPaths {
    MemberPaths {
        fork: "e".repeat(40),
        branch: BTreeSet::from([path.to_owned()]),
        merged: BTreeSet::from([path.to_owned()]),
    }
}

fn target(unit: &str) -> GateUnit {
    let mut platforms = vec!["linux-x86_64".into()];
    if plan::is_area(unit) || unit == "alpha" {
        platforms.push("macos-arm64".into());
    }
    GateUnit {
        unit: unit.into(),
        platforms,
    }
}

/// The same members in a repository without units, on two platforms.
pub(in crate::service::train) fn whole(members: usize) -> Result<TrainGate> {
    let (_, _, mut gate) = gated(&vec!["bravo"; members])?;
    gate.platforms = target("alpha").platforms;
    for member in &mut gate.members {
        member.targets.clear();
    }
    Ok(gate)
}

pub(in crate::service::train) fn member(pr: u64, unit: &str) -> (LandAsk, Judged) {
    let ask = LandAsk {
        repo: "demo".into(),
        pr,
        issue: None,
        head: format!("{:040x}", pr + 100),
        asked_at: Time::UNIX_EPOCH,
        request: format!("ask-{pr}"),
        revision: 1,
        under_way: false,
    };
    let staged = Staged {
        pr,
        main: format!("{pr:040x}"),
        head: ask.head.clone(),
        tree: format!("{:040x}", pr + 200),
        merge: format!("{:040x}", pr + 1),
    };
    let mut targets = vec![target(unit)];
    if unit == plan::KIT {
        targets.extend([target("alpha"), target("bravo")]);
    }
    let member = match unit {
        plan::REPOSITORY => paths("docs/a"),
        plan::KIT | plan::CONTRACTS => paths(&format!("{unit}/file")),
        _ => paths(&format!("units/{unit}/file")),
    };
    let change = Changes {
        unit: unit.into(),
        paths: member.combined(),
        extra_targets: BTreeSet::new(),
    };
    (
        ask,
        Judged {
            staged: Some(staged),
            main: Some(format!("{:040x}", 1)),
            change: Some(change),
            member_paths: Some(member),
            after: 100 - pr,
            targets,
            rows: json!({"alpha": {}, "bravo": {}, "repository": {}, "kit": {}, "contracts": {}}),
            ..Judged::default()
        },
    )
}

/// A train of one member for each of these units, its last tip and its gate.
pub(in crate::service::train) fn gated(
    units: &[impl AsRef<str>],
) -> Result<(Train, Tip, TrainGate)> {
    let mut train = Train {
        gate: true,
        ..Train::default()
    };
    let (mut last, mut members) = (None, Vec::new());
    for (pr, unit) in (1..).zip(units) {
        let (ask, mut judged) = member(pr, unit.as_ref());
        last = Some(Tip::new(&judged, &ask)?);
        members.push(train.admit(&ask, format!("visit-{pr}"), &mut judged)?);
    }
    let tip = last.context("no member")?;
    let gate = TrainGate {
        members,
        platforms: tip.platforms.clone(),
        search: None,
        restart: None,
        sent: None,
    };
    Ok((train, tip, gate))
}

type Tree = BTreeMap<String, String>;

fn stacked(pr: u64, unit: &str, before: &Tree, after: &Tree) -> Result<(LandAsk, Judged)> {
    let (mut ask, mut judged) = member(pr, unit);
    ask.repo = "hgl-ai".into();
    judged.rows = json!({
        "builder":{"verdicts":["linux-x86_64"]},
        "foo":{"verdicts":["linux-x86_64"]}
    });
    let paths = judged.member_paths.as_mut().unwrap();
    paths.merged = after
        .iter()
        .filter(|(path, text)| before.get(*path) != Some(*text))
        .map(|(path, _)| path.clone())
        .collect();
    paths.branch.clone_from(&paths.merged);
    for side in [&paths.branch, &paths.merged] {
        assert_eq!(plan::unit_of(&ask.repo, &judged.rows, side)?, unit);
    }
    judged.change.as_mut().unwrap().paths = paths.combined();
    // Concrete targets can reach formation with just the merged tests.
    // Area targets already need their tests on published main at admission.
    let staged = judged.staged.as_ref().unwrap();
    assert_eq!(
        plan::tests_file(&ask.repo, unit, staged),
        format!("{}:units/{unit}/tests.toml", staged.merge)
    );
    assert!(after.contains_key(&format!("units/{unit}/tests.toml")));
    Ok((ask, judged))
}

async fn single_gate(tip: &Tip, admission: Admission, tree: &Tree) -> Result<()> {
    let gate = TrainGate {
        members: vec![admission],
        platforms: Vec::new(),
        search: None,
        restart: None,
        sent: None,
    };
    let unit = &gate.members[0].targets[0].unit;
    let file = format!("units/{unit}/tests.toml");
    let (targets, jobs) = tip
        .unit_plan(&gate, async |files: &[String]| {
            assert_eq!(files, [format!("{}:{file}", gate.tip().merge)]);
            Ok(vec![tree.get(&file).cloned()])
        })
        .await?;
    assert_eq!(targets, [target(unit)]);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].revision, plan::recipe_rev(tree[&file].as_bytes()));
    assert_eq!(jobs[0].draft.body["base"], gate.members[0].staged.main);
    assert_eq!(jobs[0].draft.body["head"], gate.tip().merge);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn publish_the_plan_then_the_first_unit_before_gating_its_followups() -> Result<()> {
    let files = [
        (
            "unit.toml",
            "name='foo'\njob='Builds.'\nplatforms=['linux-x86_64']",
        ),
        (
            "recipe.toml",
            "repo='hgl-ai'\nunit='foo'\n[[step]]\nname='compile'\nrun='true'",
        ),
        (
            "tests.toml",
            "repo='hgl-ai'\nunit='foo'\n[[step]]\nname='unit'\nrun='true'",
        ),
    ];
    let base: Tree = files
        .iter()
        .map(|(name, text)| {
            (
                format!("units/builder/{name}"),
                text.replace("foo", "builder"),
            )
        })
        .collect();
    let mut planned = base.clone();
    for (name, text) in files {
        planned.insert(
            format!("units/builder/plans/hgl-ai/foo/{name}"),
            text.into(),
        );
    }
    let mut created = planned.clone();
    for (name, text) in files {
        created.insert(format!("units/foo/{name}"), text.into());
    }
    created.insert("units/foo/src/lib.rs".into(), "pub fn foo() {}".into());
    let mut tests = created.clone();
    tests
        .get_mut("units/foo/tests.toml")
        .unwrap()
        .push_str("\n[[step]]\nname='follow-up'\nrun='true'\n");
    let mut script = created.clone();
    script.insert(
        "units/foo/scripts/check.sh".into(),
        "#!/bin/sh\ntrue\n".into(),
    );

    for (first, main, one, two) in [
        ("builder", &base, &planned, &created),
        ("foo", &planned, &created, &tests),
        ("foo", &planned, &created, &script),
    ] {
        let mut train = Train::live(Batch::Host(16));
        let (a, mut first) = stacked(1, first, main, one)?;
        let (b, mut second) = stacked(2, "foo", one, two)?;
        assert_eq!(first.rows, second.rows);
        let published = first.main.clone().unwrap();
        let inventory = async |at: &str| {
            assert_eq!(at, published);
            Ok(BTreeSet::from(["builder".into()]))
        };
        let tip = train
            .compatible_tip(&first, &a, async |_| unreachable!())
            .await?;
        let active = train.admit(&a, "visit-1".into(), &mut first)?;
        assert!(train.include(true, 1, 1, true)?);
        let err = train
            .compatible_tip(&second, &b, inventory)
            .await
            .err()
            .unwrap();
        let reason = err.downcast_ref::<Unmet>().unwrap();
        assert!(reason.is_on(5) && !reason.is_end() && !reason.gate_failed());
        let queued = train.admit(&b, "visit-2".into(), &mut second)?;
        assert!(!train.include(true, 2, 1, true)?);
        assert_eq!(queued.staged.main, active.staged.merge);
        single_gate(&tip, active, one).await?;

        train.start_formation();
        let (b, mut next) = stacked(2, "foo", one, two)?;
        next.main = Some(tip.staged.merge.clone());
        let fresh = train
            .compatible_tip(&next, &b, async |_| unreachable!())
            .await?;
        let admitted = train.admit(&b, queued.visit, &mut next)?;
        single_gate(&fresh, admitted, two).await?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_new_unit_or_its_plan_must_land_first_in_any_repository() -> Result<()> {
    let (ask, foo) = member(2, "foo");
    for (unit, path) in [
        ("foo", "units/foo/unit.toml"),
        ("builder", "units/builder/plans/demo/foo/recipe.toml"),
    ] {
        let (mut train, _, _) = gated(&[unit])?;
        train.member_paths[0] = paths(path);
        let before = async |_: &str| Ok(BTreeSet::from(["builder".into()]));
        let result = train.compatible_tip(&foo, &ask, before).await;
        let err = result.err().unwrap();
        assert!(err.downcast_ref::<Unmet>().is_some_and(|e| e.is_on(5)));
        train
            .compatible_tip(&foo, &ask, async |_| {
                Ok(BTreeSet::from(["builder".into(), "foo".into()]))
            })
            .await?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_consumers_of_a_changed_reviewed_plan_wait() -> Result<()> {
    let (mut train, _, _) = gated(&["builder", "bravo"])?;
    let (mut ask, judged) = member(3, "bravo");
    ask.repo = "hgl-ai".into();
    async fn established(_: &str) -> Result<BTreeSet<String>> {
        Ok(BTreeSet::from(["builder".into(), "bravo".into()]))
    }
    train.compatible_tip(&judged, &ask, established).await?;
    let (_, foo) = member(3, "foo");
    for other in [
        "hgl-ai/foobar",
        "demo/foo",
        "hgl-ai/kit",
        "hgl-ai/contracts",
    ] {
        train.member_paths[0] = paths(&format!("units/builder/plans/{other}/tests.toml"));
        train.compatible_tip(&foo, &ask, established).await?;
        if let Some(area) = other.strip_prefix("hgl-ai/").filter(|u| plan::is_area(u)) {
            let (_, consumer) = member(3, area);
            assert!(
                train
                    .compatible_tip(&consumer, &ask, established)
                    .await
                    .is_err()
            );
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn one_gate_uses_the_published_base_and_tip_while_the_next_train_grows() -> Result<()> {
    let (mut train, tip, gate) = gated(&["bravo", "kit", "contracts", "alpha", "bravo"])?;
    let mut ready = gate.members.clone();
    assert_eq!(gate.members[4].overlaps, [1]);
    assert_eq!(gate.after(), 99);
    let request = gate.request()?;
    for pr in 6..=8 {
        let (ask, mut judged) = member(pr, "later");
        assert!(!train.include(true, ready.len(), gate.width(), false)?);
        ready.push(train.admit(&ask, format!("visit-{pr}"), &mut judged)?);
    }
    assert_eq!(ready[7].targets, [target("later")]);
    assert_eq!(gate.request()?, request);
    let base = &gate.members[0].staged.main;
    let head = &gate.tip().merge;
    let (targets, jobs) = tip
        .unit_plan(&gate, async |files: &[String]| {
            assert_eq!(
                files,
                [
                    format!("{head}:units/bravo/tests.toml"),
                    format!("{base}:units/builder/plans/demo/kit/tests.toml"),
                    format!("{head}:units/alpha/tests.toml"),
                    format!("{base}:units/builder/plans/demo/contracts/tests.toml"),
                ]
            );
            Ok(files.iter().cloned().map(Some).collect())
        })
        .await?;
    assert_eq!(targets, ["bravo", "kit", "alpha", "contracts"].map(target));
    let mut ids = BTreeSet::new();
    assert_eq!(jobs.len(), 7);
    for (pair, (unit, platform)) in jobs.iter().zip(
        targets
            .iter()
            .flat_map(|t| t.platforms.iter().map(|p| (&t.unit, p))),
    ) {
        let UnitPair {
            revision,
            draft: job,
            ..
        } = pair;
        assert!(ids.insert(job.id.as_ref().unwrap()));
        assert_eq!(
            *revision,
            plan::recipe_rev(plan::tests_file("demo", unit, &tip.staged).as_bytes())
        );
        assert_eq!(job.body["unit"], *unit);
        assert_eq!(job.body["platform"], platform.split_once('-').unwrap().0);
        assert_eq!(job.body["head"], *head);
        assert_eq!(job.body["base"], *base);
        assert_eq!(job.body["issue"], 5);
        assert_eq!(job.body["full"], true);
    }
    train.active = gate.width();
    train.targets = targets.clone();
    let (_, mut status) = member(1, "bravo");
    train.describe(1, &mut status);
    assert_eq!(status.targets, targets);
    assert_eq!(ready[0].targets, [target("bravo")]);
    assert!(
        tip.unit_plan(&gate, async |files: &[String]| Ok(vec![None; files.len()]))
            .await
            .is_err()
    );
    let mut moved = gate;
    moved.members[0].staged.main = "b".repeat(40);
    assert!(
        tip.unit_plan(&moved, async |files: &[String]| Ok(vec![
            Some(String::new());
            files.len()
        ]))
        .await
        .is_err()
    );
    Ok(())
}

/// Nine files that each fit, and that one batch refuses together.
#[tokio::test(start_paused = true)]
async fn the_plans_of_many_units_are_read_in_groups_that_fit() -> Result<()> {
    let units: Vec<_> = (1..=9).map(|n| format!("u{n}")).collect();
    let (_, tip, gate) = gated(&units)?;
    let asked = std::cell::RefCell::new(Vec::new());
    let read = async |files: &[String]| {
        ensure!(
            files.len() * (960 << 10) <= 8 << 20,
            "the batch is too large"
        );
        asked.borrow_mut().extend_from_slice(files);
        Ok(files.iter().cloned().map(Some).collect())
    };
    let (targets, jobs) = tip.unit_plan(&gate, read).await?;
    let files: Vec<_> = units
        .iter()
        .map(|unit| plan::tests_file("demo", unit, &tip.staged))
        .collect();
    assert_eq!(*asked.borrow(), files);
    assert!(targets.iter().map(|t| &t.unit).eq(&units));
    let revisions = files.iter().map(|file| plan::recipe_rev(file.as_bytes()));
    assert!(jobs.iter().map(|pair| pair.revision).eq(revisions));
    // The files of one group cannot stand in for those of another.
    let short = async |files: &[String]| Ok(vec![Some(String::new()); files.len() - 1]);
    assert!(tip.unit_plan(&gate, short).await.is_err());
    Ok(())
}

/// hgl-ai#7195
#[test]
fn a_member_that_was_passed_over_says_why_behind_the_next_gate() -> Result<()> {
    let (mut train, _, _) = gated(&["bravo", "alpha"])?;
    train.active = 1;
    let line = |train: &Train, pr| -> Result<String> {
        let (_, mut judged) = member(pr, "bravo");
        train.describe(pr, &mut judged);
        let unmet = judged.standing.unmet();
        let row = unmet.iter().find(|row| row["item"] == 5);
        let record = row.and_then(|row| row["record"].as_str());
        Ok(record.context("no line 5")?.to_owned())
    };
    let waits = "waiting for the preceding train to land";
    assert_eq!(line(&train, 2)?, waits);
    let asks = [1, 2].map(|pr| member(pr, "bravo").0);
    let mut saved = BTreeMap::from([
        (asks[0].request.clone(), "stale".to_owned()),
        (asks[1].request.clone(), "omits src/x".to_owned()),
    ]);
    train.see_passed_over(asks.iter(), &saved);
    assert_eq!(
        line(&train, 2)?,
        format!("passed over: omits src/x. Now {waits}")
    );
    // This one is in the gate now.
    assert_eq!(line(&train, 1)?, "waiting for the train gate");
    train.isolating = Some("isolating a failure".into());
    assert_eq!(
        line(&train, 2)?,
        "passed over: omits src/x. Now isolating a failure"
    );
    assert_eq!(line(&train, 1)?, "isolating a failure");
    train.draining = Some("the old tip".into());
    assert_eq!(
        line(&train, 2)?,
        "passed over: omits src/x. Now waiting for the earlier gate on the old tip to finish"
    );
    // The same look can find in its second pass that the next gate takes it.
    (train.draining, train.isolating) = (None, None);
    saved.remove(&asks[1].request);
    train.start_formation();
    let (ask, mut judged) = member(1, "bravo");
    train.admit(&ask, "visit-1".into(), &mut judged)?;
    let (ask, mut judged) = member(2, "alpha");
    train.admit(&ask, "visit-2".into(), &mut judged)?;
    train.active = 1;
    train.see_passed_over(asks.iter(), &saved);
    assert_eq!(line(&train, 2)?, waits);
    Ok(())
}

#[test]
fn root_triggers_are_checked_on_both_sides_and_at_the_tip() -> Result<()> {
    let tests = "[[step]]\nname='cut'\n[release]\npaths=['release']\nsteps=['cut']";
    let cut = paths("release/a");
    let ordinary = paths("docs/a");
    let mut renamed = paths("release/a");
    renamed.merged = ordinary.merged.clone();
    let check = |earlier: &[MemberPaths], next: &MemberPaths, compared: &MemberPaths| {
        Change::unit_train(tests, earlier, next, &compared.merged)
    };
    check(&[], &cut, &cut)?;
    assert!(check(&[], &renamed, &cut).is_err());
    assert!(check(&[], &renamed, &ordinary).is_err());
    assert!(check(&[], &cut, &ordinary).is_err());
    assert!(check(&[cut], &ordinary, &ordinary).is_err());
    for file in ["tests.toml", "recipe.toml"] {
        let recipe = paths(file);
        check(&[], &recipe, &recipe)?;
        assert!(check(std::slice::from_ref(&ordinary), &recipe, &recipe).is_err());
        assert!(check(&[recipe], &ordinary, &ordinary).is_err());
    }
    // Full mode covers a cancelled non-trigger path.
    check(&[paths("docs/b")], &ordinary, &ordinary)?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn even_a_root_only_member_in_a_unit_repository_requires_full_coverage() -> Result<()> {
    let mut train = Train {
        gate: true,
        ..Train::default()
    };
    let (ask, mut judged) = member(1, plan::REPOSITORY);
    let mut tip = Tip::new(&judged, &ask)?;
    let next = judged.member_paths.as_ref().unwrap();
    tip.root = Some((
        Change::unit_train("", &[], next, &next.merged)?,
        plan::recipe_rev(b""),
    ));
    let gate = TrainGate {
        members: vec![train.admit(&ask, "visit".into(), &mut judged)?],
        platforms: tip.platforms.clone(),
        search: None,
        restart: None,
        sent: None,
    };
    let (_, jobs) = tip
        .unit_plan(&gate, async |_: &[String]| Ok(vec![Some(String::new())]))
        .await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].draft.body["full"], true);
    assert!(
        tip.unit_plan(&gate, async |_: &[String]| Ok(vec![Some("changed".into())]))
            .await
            .is_err()
    );
    assert!(train.include(true, 1, 1, true)?);
    assert!(!train.include(true, 2, 1, true)?);
    assert!(Train::live(Batch::Host(16)).include(true, 0, 0, true)?);
    assert!(Train::live(Batch::Host(16)).include(false, 0, 0, true)?);
    Ok(())
}
/// A backlog with a large unrelated history. The group has work both in the
/// persistent index and on the open pages. Count actual cache misses and hub
/// writes, including after another task changes the tail.
#[tokio::test(start_paused = true)]
async fn twenty_known_members_do_not_reread_evidence() -> Result<()> {
    use crate::evidence::Target;
    use hgl_ai_kit::{About, hub::memory::MemoryHub};
    let (hub, _) = MemoryHub::scripted();
    let forge = hub.connect("forge");
    let mut h = History::open(Arc::new(hub.connect("lander")), &Figures::default()).await?;
    let figures = Figures {
        evidence_batch: 64,
        ..Figures::default()
    };
    let mut deliveries = Vec::new();
    for i in 0..4917 {
        let pr = if i % 250 == 0 { 1 + i / 250 } else { 999 };
        let about = About {
            repo: Some("demo".into()),
            pr: Some(pr),
            issue: Some(pr + 100),
            ..Default::default()
        };
        let body = json!({"pr":pr, "kind":"pull-request-opened", "text":"x".repeat(800)});
        deliveries.push(
            forge
                .publish(Draft::new("evt.forge.pr", body).about(about))
                .await?
                .place,
        );
    }
    for at in deliveries {
        h.take(&forge.read_at(&at).await?.unwrap(), &figures)
            .await?;
    }

    assert_eq!(h.through(), 4917);
    let writes = hub.writes();
    let pages = writes
        .iter()
        .filter(|w| w.name.starts_with("doc.lander.evidence.page."))
        .count();
    let heads = writes
        .iter()
        .filter(|w| w.name == "doc.lander.evidence")
        .count();
    assert!(pages < 150 && heads < 150);
    drop(writes);
    let mut h = History::load(Arc::new(hub.connect("lander")), &figures).await?;
    let group = async |h: &mut History| -> Result<()> {
        let mut train = Train {
            gate: true,
            ..Train::default()
        };
        let mut members = Vec::new();
        for pr in 1..=20 {
            let (mut ask, mut judged) = member(pr, "bravo");
            ask.issue = h.task_of("demo", pr).await?;
            assert_eq!(ask.issue, Some(pr + 100));
            let target = Target {
                repo: &ask.repo,
                issue: ask.task(),
                pr,
                head: &ask.head,
                main: "",
            };
            let view = h.view(target, risk::Issues::new()).await?;
            assert_eq!(view.events.len(), 1);
            assert_eq!(view.through, h.through());
            judged.after = view.events[0].place.seq;
            members.push(train.admit(&ask, format!("visit-{pr}"), &mut judged)?);
        }
        let gate = TrainGate {
            members,
            platforms: vec![],
            search: None,
            restart: None,
            sent: None,
        };
        assert_eq!(gate.tip().pr, 20);
        gate.request()?;
        Ok(())
    };
    // This paused test runs on one thread. Count inside subjects and
    // Pull::of so a full scan that hits no hub documents is visible too.
    let calls = || {
        (
            history::SUBJECT_CALLS.get(),
            crate::visits::PULL_CALLS.get(),
        )
    };
    let (subjects, pulls) = calls();
    group(&mut h).await?;
    assert_eq!(calls(), (subjects, pulls));
    let reads = h.read_counts();
    assert!(reads.0 > 0 && reads.0 <= 20);
    let before = hub.writes().len();
    let at = forge
        .publish(Draft::new("evt.forge.comment", json!({"pr":999})))
        .await?
        .place;
    let other = forge.read_at(&at).await?.unwrap();
    h.take(&other, &figures).await?;
    assert_eq!(calls(), (subjects + 1, pulls + 1));
    group(&mut h).await?;
    assert_eq!(calls(), (subjects + 1, pulls + 1));
    assert_eq!(h.read_counts(), reads);
    assert_eq!(hub.writes().len(), before + 2);
    eprintln!(
        "4917 places: {pages} page writes, {heads} head writes, cold group reads {reads:?}, warm group reads 0"
    );
    Ok(())
}
