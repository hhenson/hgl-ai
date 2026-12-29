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
    };
    Ok((train, tip, gate))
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
        .unit_plan(&gate, async |files| {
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
    for ((revision, job), (unit, platform)) in jobs.iter().zip(
        targets
            .iter()
            .flat_map(|t| t.platforms.iter().map(|p| (&t.unit, p))),
    ) {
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
        tip.unit_plan(&gate, async |files| Ok(vec![None; files.len()]))
            .await
            .is_err()
    );
    let mut moved = gate;
    moved.members[0].staged.main = "b".repeat(40);
    assert!(
        tip.unit_plan(&moved, async |files| Ok(vec![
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
    assert!(jobs.iter().map(|(revision, _)| *revision).eq(revisions));
    // The files of one group cannot stand in for those of another.
    let short = async |files: &[String]| Ok(vec![Some(String::new()); files.len() - 1]);
    assert!(tip.unit_plan(&gate, short).await.is_err());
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
    };
    let (_, jobs) = tip
        .unit_plan(&gate, async |_| Ok(vec![Some(String::new())]))
        .await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].1.body["full"], true);
    assert!(
        tip.unit_plan(&gate, async |_| Ok(vec![Some("changed".into())]))
            .await
            .is_err()
    );
    assert!(train.include(true, 1, 1, true)?);
    assert!(!train.include(true, 2, 1, true)?);
    assert!(Train::live().include(true, 0, 0, true)?);
    assert!(Train::live().include(false, 0, 0, true)?);
    Ok(())
}
