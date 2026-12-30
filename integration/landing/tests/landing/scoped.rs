//! The same programs where the lander writes marks that name their tasks
//! (`[lander] write_scoped`, hgl-ai#7138): v7 `units` for a repository of units on
//! trains, v6 for one with a single gate. In each push something is stored after the
//! lander's last read. Only a turn of another task lets the refs move.
use crate::{
    UNITS,
    barrier::{Barrier, Retried, TURN, counted, mark_of, retried},
    peers,
    tasks::{Farm, Task},
};
use hgl_ai_kit::{About, Hub, testing::layout::LaidOut};
use serde_json::{Value, json};

const PLATFORM: &str = "linux-x86_64";
const WHOLE: &str = "repository";

/// Which marks the lander writes, and the repository and settings that they need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marks {
    /// v1. Each unit has its own gate.
    Strict,
    /// v7 `units`. The repository is on trains.
    Units,
    /// v6. The repository has one gate.
    Repository,
}

impl Marks {
    /// The owner's rows: one for each gate.
    pub fn landing(self) -> String {
        let gates: &[&str] = match self {
            Self::Repository => &[WHOLE],
            _ => &UNITS,
        };
        let mut text =
            "[landing]\noverriders=['operator']\n[github.gate.demo]\ntier3_paths=[]\n".to_owned();
        for gate in gates {
            text += &format!("[github.gate.demo.units.{gate}]\nverdicts=['{PLATFORM}']\n");
        }
        text
    }

    /// More of `[receiver]`. The builder's judge is of another repository.
    pub fn receiver(self) -> &'static str {
        match self {
            Self::Units => "unit_train_repositories = [\"demo\"]\njudge_repository = \"judge\"\n",
            _ => "",
        }
    }

    /// More of `[lander]`.
    pub fn lander(self) -> &'static str {
        match self {
            Self::Strict => "",
            Self::Units => "write_scoped = true\ntrain_repositories = [\"demo\"]\n",
            Self::Repository => "write_scoped = true\n",
        }
    }

    /// The first commit. For a scoped mark the receiver reads the recipes itself.
    pub fn files(self) -> Vec<(String, String)> {
        let owner = |unit: &str| format!("repo = \"demo\"\nunit = \"{unit}\"\n");
        let recipe = |unit: &str, step: &str| {
            let owner = owner(unit);
            format!("{owner}\n[[step]]\nname = \"{step}\"\nrun = \"true\"\n")
        };
        let mut files = Vec::new();
        let mut put = |path: String, text: String| files.push((path, text));
        if self == Self::Repository {
            put("recipe.toml".into(), recipe(WHOLE, "compile"));
            put("tests.toml".into(), recipe(WHOLE, "unit"));
            return files;
        }
        for unit in UNITS {
            let tests = format!("units/{unit}/tests.toml");
            if self == Self::Strict {
                put(tests, owner(unit));
                continue;
            }
            put(tests, recipe(unit, "unit"));
            put(format!("units/{unit}/recipe.toml"), recipe(unit, "compile"));
            put(
                format!("units/{unit}/unit.toml"),
                format!("name = \"{unit}\"\njob = \"Lands.\"\nplatforms = [\"{PLATFORM}\"]\n"),
            );
        }
        files
    }

    /// The gate of a change of this unit.
    pub fn target(self, unit: &str) -> &str {
        match self {
            Self::Repository => WHOLE,
            _ => unit,
        }
    }

    /// The commit that the gate runs on: of a train it is the tip.
    pub fn judged<'a>(self, head: &'a str, merge: &'a str) -> &'a str {
        match self {
            Self::Units => merge,
            _ => head,
        }
    }

    /// The units that `evt.lander.landed` has for the deployment.
    pub fn deployed(self, unit: &str) -> Value {
        match self {
            Self::Repository => json!([]),
            _ => json!([{"unit": unit, "platforms": [PLATFORM]}]),
        }
    }

    /// Check that the mark of this landing names its task and its gate. It returns the
    /// place up to which the lander had read the turns.
    fn check(self, mark: &Value, task: &Task, merge: &str) -> u64 {
        let land = &mark["land"];
        assert_eq!(land["by"], "rules");
        assert_eq!(land["repo"], "demo", "{mark}");
        assert_eq!(land["base"], *task.main);
        let member = match self {
            Self::Strict => panic!("a strict mark names no task"),
            Self::Repository => {
                assert_eq!(mark["v"], 6, "{mark}");
                land
            }
            Self::Units => {
                assert_eq!(mark["v"], 7, "{mark}");
                assert_eq!(land["mode"], "units");
                assert_eq!(land["tip"], *merge);
                let [gate] = &land["gate"].as_array().unwrap()[..] else {
                    panic!("not one gate: {mark}");
                };
                assert_eq!(gate["unit"], *task.unit);
                assert_eq!(gate["platform"], PLATFORM);
                let [member] = &land["members"].as_array().unwrap()[..] else {
                    panic!("not one member: {mark}");
                };
                member
            }
        };
        assert_eq!(member["pr"], json!(task.about.pr));
        assert_eq!(member["issue"], json!(task.about.issue));
        assert_eq!(member["head"], *task.head);
        let bounds = land["evidence"]["hub"].as_array().unwrap().iter();
        let turns = bounds.filter(|b| b["stream"] == "EVT" && b["subject"] == TURN);
        let after = turns.map(|b| b["after"].as_u64().unwrap()).max();
        after.expect("a bound on the turns")
    }
}

pub async fn land(hub: &LaidOut, farm: &mut Farm<'_>, barrier: &mut Barrier<'_>) {
    let marks = farm.marks;

    // A turn of another task of the same repository: the first attempt moves both refs.
    let first = farm.start("demo", "a").await;
    let fence = barrier.ask(farm, &first).await;
    let other = About {
        repo: Some("demo".into()),
        issue: Some(999),
        head: Some(first.main.clone()),
        ..Default::default()
    };
    let turn = peers::turn(&other, &first.main);
    let late = farm.bridge.publish(turn).await.unwrap().place.seq;
    barrier.open().await;
    let merge = farm.landed(&first).await;
    let attempts = counted(farm, 1).await;
    assert_eq!(attempts[0]["outcome"], "landed", "{attempts:?}");
    let mark = mark_of(farm, &fence, &attempts[0]).await;
    let mark = mark.expect("the mark of the landing");
    // The lander had not read that turn, so it was the receiver that let it pass.
    assert!(marks.check(&mark, &first, &merge) < late, "{mark}");
    farm.closed(&first, &merge).await;

    // A turn of the member's own reviewer: neither ref moves. The next attempt has read it.
    let second = farm.start("extra", "b").await;
    let turn = peers::read(&second.about);
    let landed = Box::pin(retried(barrier, farm, &second, turn, 1)).await;
    let Retried { late, merge, mark } = landed;
    assert!(marks.check(&mark, &second, &merge) >= late, "{mark}");

    // A place that nobody can read: neither ref moves. The lander cannot get past it
    // either, so this comes last, and from here on the test takes no event.
    let third = farm.start("demo", "c").await;
    let fence = barrier.ask(farm, &third).await;
    let sent = hub.admin().publish(TURN, "broken".into()).await.unwrap();
    let broken = sent.await.unwrap().sequence;
    barrier.refused(farm.forge, &third, &fence).await;
    let attempts = counted(farm, 4).await;
    let refused = &attempts[3];
    let why = refused["outcome"]["other"].as_str().unwrap_or_default();
    let place = format!("unreadable EVT place {broken}");
    assert!(why.contains(&place), "{refused}");
    assert_eq!(mark_of(farm, &fence, refused).await, None);
}
