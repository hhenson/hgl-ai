//! #6010, replay-20261226.jsonl.gz, hgl-compiler rows in [16:45, 19:25) UTC.
//! Compare only asks with a Forge merge of that PR and head in the cut.
//! Count gate rebuilds and exclude Ready work and tester runs.
use super::*;
use chrono::Duration;
use hgl_ai_kit::clock::parse_stamp;

#[derive(Debug, Default, PartialEq)]
struct Totals {
    builds: usize,
    build_seconds: u64,
    waits: Vec<i64>,
}

impl Totals {
    fn report(&self, name: &str) {
        let n = self.waits.len() as f64;
        println!(
            "{name}: {} builds ({:.2}/landing), {:.2} build minutes, {:.3} mean hours from ask to merge",
            self.builds,
            self.builds as f64 / n,
            self.build_seconds as f64 / 60.,
            self.waits.iter().sum::<i64>() as f64 / n / 3600.
        );
    }
}

struct Change {
    pr: u64,
    asked: Time,
    // First gate on the ask's main. The export has no macOS test verdict.
    linux_seconds: u64,
    macos_seconds: u64,
    elapsed: Duration,
}

fn time(value: &Value) -> Time {
    parse_stamp(value.as_str().unwrap()).unwrap()
}

fn recorded() -> Result<(Vec<Change>, Totals)> {
    let rows = include_str!("replay-20261226.jsonl")
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rows.len(), 103);
    assert!(rows.iter().all(|r| r["repo"] == "hgl-compiler"));
    assert!(
        rows.windows(2)
            .all(|w| time(&w[0]["time"]) <= time(&w[1]["time"]))
    );

    let mut changes = Vec::new();
    let mut totals = Totals::default();
    for ask in rows.iter().filter(|r| r["kind"] == "lander.ask") {
        let pr = ask["pr"].as_u64().unwrap();
        let asked = time(&ask["asked"]);
        let same = || {
            rows.iter()
                .filter(|r| r["pr"] == pr && r["head"] == ask["head"])
        };
        let Some(merge) = same().find(|r| r["kind"] == "forge.merged") else {
            assert_eq!(pr, 3268);
            assert!(same().any(|r| r["kind"] == "lander.refused" && r["why"] == "CONFLICT"));
            continue;
        };
        let merged = time(&merge["time"]);
        totals.waits.push((merged - asked).num_seconds());
        let gate = || same().filter(|r| r["purpose"] == "gate");
        let builds = || gate().filter(|r| r["kind"] == "builder.built");
        for build in builds() {
            assert!((asked..=merged).contains(&time(&build["time"])));
            totals.builds += 1;
            totals.build_seconds += build["seconds"].as_u64().unwrap();
        }
        let initial = |platform: &str| {
            builds()
                .find(|r| r["platform"] == platform && r["base"] == ask["main"])
                .unwrap()
        };
        let linux = initial("linux");
        let macos = initial("macos");
        let verdict = gate()
            .find(|r| r["kind"] == "tester.verdict" && r["build"] == linux["id"])
            .unwrap();
        for row in [linux, macos, verdict] {
            assert_eq!(row["result"], "pass");
            assert_eq!(row["tree"], linux["tree"]);
        }
        changes.push(Change {
            pr,
            asked,
            linux_seconds: linux["seconds"].as_u64().unwrap(),
            macos_seconds: macos["seconds"].as_u64().unwrap(),
            elapsed: time(&verdict["time"]).max(time(&macos["time"])) - asked,
        });
    }
    Ok((changes, totals))
}

/// For the requests on a shared tip use the
/// longest initial build per platform and the longest initial gate interval.
/// Play success with no extra delay or intervening pushes.
async fn finish(run: &Run, tip: &Staged, members: &[Change], totals: &mut Totals) -> Result<()> {
    let requests = stated(&run.hub, GATE);
    let pair = &requests[totals.builds..];
    assert_eq!(pair.len(), 2);
    assert_ne!(pair[0].body["platform"], pair[1].body["platform"]);
    assert_eq!(pair[0].env.time, pair[1].env.time);
    let main = run.fleet.on(MAIN).await?;
    for request in pair {
        assert_eq!(request.body["head"], tip.merge);
        assert_eq!(request.body["base"], main);
        let platform = request.body["platform"].as_str().unwrap();
        let cost = |c: &Change| match platform {
            "linux" => c.linux_seconds,
            "macos" => c.macos_seconds,
            _ => panic!("unexpected platform {platform}"),
        };
        totals.builds += 1;
        totals.build_seconds += members.iter().map(cost).max().unwrap();
    }
    let duration = members.iter().map(|c| c.elapsed).max().unwrap();
    run.fleet.clock.set(pair[0].env.time + duration);
    pass_tip(run, tip).await?;
    assert!(run.lander.exercise_train("demo").await?);
    assert_eq!(run.fleet.on(MAIN).await?, tip.merge);
    assert_eq!(stated(&run.hub, GATE).len(), totals.builds);
    Ok(())
}

/// The export lacks file contents. Play independent files on the same base,
/// mapping the matched heads in ask order to the rig's PRs 34 and 35.
async fn replay(changes: &[Change], immediate: bool) -> Result<Totals> {
    let files = changes
        .iter()
        .map(|c| format!("src/{}", c.pr))
        .collect::<Vec<_>>();
    let paths = files.iter().map(String::as_str).collect::<Vec<_>>();
    let (run, asks) = repository(&paths, 0).await?;
    // One lease spans the jumps between events. There is no background
    // renewal loop in the train preview.
    run.fleet.figures("lease_seconds=7200")?;
    let mut totals = Totals::default();
    let start = run.fleet.clock.now();
    for (i, ask) in asks.into_iter().enumerate() {
        run.fleet
            .clock
            .set(start + (changes[i].asked - changes[0].asked));
        assert_eq!(
            run.fleet.ask("coordinator", ask).await?.state,
            Said::Accepted
        );
        if immediate && i == 0 {
            assert!(!run.lander.exercise_train("demo").await?);
            assert_eq!(stated(&run.hub, GATE).len(), 2);
        }
    }
    caught_up(&run).await?;
    let (stack, passed) = run.lander.preview_train_gate("demo").await?;
    assert!(!passed);
    assert_eq!(stack.len(), 2);
    if immediate {
        finish(&run, &stack[0], &changes[..1], &mut totals).await?;
        assert_eq!(landings(&run.hub), [34]);
        let (next, passed) = run.lander.preview_train_gate("demo").await?;
        assert!(!passed);
        assert_eq!(next, stack[1..]);
        finish(&run, &next[0], &changes[1..], &mut totals).await?;
    } else {
        finish(&run, &stack[1], changes, &mut totals).await?;
    }
    assert_eq!(landings(&run.hub), [34, 35]);
    let pushes = attempts(&run.fleet.rig.primary);
    if immediate {
        // A one-member train uses the single-PR mark.
        assert_eq!(pushes.len(), 2);
        for (push, pr) in pushes.iter().zip([34, 35]) {
            assert_eq!(push["v"], 1);
            assert_eq!(push["land"]["pr"], pr);
        }
    } else {
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0]["v"], 2);
        let members = pushes[0]["land"]["members"].as_array().unwrap();
        let prs: Vec<_> = members.iter().map(|m| m["pr"].as_u64().unwrap()).collect();
        assert_eq!(prs, [34, 35]);
    }
    let asks = stated(&run.hub, "req.lander.land");
    assert_eq!(asks.len(), changes.len());
    for (event, ask) in stated(&run.hub, LANDED).iter().zip(asks) {
        totals
            .waits
            .push((event.env.time - ask.env.time).num_seconds());
    }
    run.running.stop().await?;
    Ok(totals)
}

#[tokio::test]
async fn compiler_asks_of_26_december() -> Result<()> {
    let (changes, actual) = recorded()?;
    assert_eq!(
        changes.iter().map(|c| c.pr).collect::<Vec<_>>(),
        [3591, 3592]
    );
    let separate = replay(&changes, true).await?;
    let together = replay(&changes, false).await?;
    actual.report("Recorded");
    separate.report("First look at first ask");
    together.report("First look at second ask");
    assert_eq!(
        actual,
        Totals {
            builds: 19,
            build_seconds: 19074,
            waits: vec![8965, 8955]
        }
    );
    assert_eq!(
        separate,
        Totals {
            builds: 4,
            build_seconds: 2694,
            waits: vec![1994, 3952]
        }
    );
    assert_eq!(
        together,
        Totals {
            builds: 2,
            build_seconds: 1369,
            waits: vec![2004, 1994]
        }
    );
    Ok(())
}
