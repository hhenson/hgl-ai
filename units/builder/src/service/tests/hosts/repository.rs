//! hgl-ai#3542: a repository without `units/` is one unit, at its root.
use super::*;

const STD: &str = "hgl_std";
const CORE: &str = "hgl_core";

fn ask(repo: &str, id: &str, head: &str) -> Value {
    let mut b = ready(id).body;
    b["repo"] = repo.into();
    b["unit"] = "repository".into();
    b["head"] = head.into();
    b
}

/// Its landing deploys nothing, so the task's place waits for no build. Older landings
/// name the kit and the contracts, which run nowhere.
#[tokio::test(start_paused = true)]
async fn a_landing_without_artifacts_frees_the_task_in_either_order() {
    let head = "a".repeat(40);
    let platforms = ["linux-x86_64", "macos-arm64"];
    let area = |unit: &str| json!({"unit":unit,"platforms":platforms});
    for (repo, units) in [
        (STD, json!([])),
        ("hgl-ai", json!([])),
        ("hgl-ai", json!([area("kit")])),
        ("hgl-ai", json!([area("contracts"), area("kit")])),
    ] {
        for (landed_first, restart) in [(true, false), (false, false), (true, true), (false, true)]
        {
            let (memory, _) = fleet();
            let mut site = Site::scripted(&memory, LINUX).await;
            let script = site.worker.lane.cfg.script.clone().unwrap();
            let mut landing = landed(&head);
            landing.env.about.as_mut().unwrap().repo = Some(repo.into());
            landing.body["units"] = units.clone();
            let about = landing.env.about.clone().unwrap();
            let issue = about.issue.unwrap();
            let end = json!({"env":{"id":"decision","kind":"evt.coordinator.decision","v":2,
                    "time":"20261218T172001Z","sender":"coordinator","about":{"repo":repo,"issue":issue}},
                    "body":{"action":"landed","state":"applied","trigger":0}});
            let place = hgl_ai_kit::Place::new("EVT", 2);
            let end = Message::decode(end.to_string().as_bytes(), place).unwrap();
            let (first, second) = if landed_first {
                (&landing, &end)
            } else {
                (&end, &landing)
            };
            site.worker.handle(site.h.clone(), first).await.unwrap();
            assert!(script.tree.lock().unwrap().removed.is_empty());
            if restart {
                let mut lane = Lane::for_shell(site.worker.lane.cfg.clone()).await.unwrap();
                lane.exec = site.worker.lane.exec.clone();
                site.worker = Worker::new(lane);
                site.worker.reconcile_runs(site.h.clone()).await.unwrap();
                assert!(script.tree.lock().unwrap().removed.is_empty());
            }
            // The hub gives an event again whose answer was lost.
            for event in [second, second, first] {
                site.worker.handle(site.h.clone(), event).await.unwrap();
            }
            assert_eq!(
                script.tree.lock().unwrap().removed,
                [format!("{LINUX}={repo}={issue} --life 0")],
                "{units} {landed_first} {restart}"
            );
            assert!(records(site.h.as_ref()).await.unwrap().is_empty());
            let claims = site.h.doc_keys(landing::CLAIMS).await.unwrap();
            assert!(claims.is_empty(), "{claims:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn each_repository_has_its_own_installed_recipe() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let cfg = &site.worker.lane.cfg;
    let placement = cfg.root.join("placement");
    // hgl-ai's are where they were. No other place can be the file of one of its units.
    assert_eq!(cfg.installed_recipes("hgl-ai"), placement);
    for repo in [STD, CORE, "hgl-ai"] {
        let dir = cfg.installed_recipes(repo);
        assert!(repo == "hgl-ai" || dir == placement.join(format!("repo={repo}")));
        fs::create_dir_all(&dir).unwrap();
        let recipe = format!(
            "repo='{repo}'\nunit='repository'\n[[step]]\nname='of-{}'\nrun='true'\n",
            repo.replace('_', "-")
        );
        fs::write(dir.join("repository"), recipe).unwrap();
    }
    let head = "a".repeat(40);
    for repo in [STD, CORE, "hgl-ai"] {
        let b = ask(repo, FIRST, &head);
        let data = site
            .worker
            .placement_data(site.h.as_ref(), &b)
            .await
            .unwrap();
        let recipe = data.recipe.unwrap();
        assert_eq!(recipe.repo, repo);
        assert_eq!(
            recipe.steps[0].name,
            format!("of-{}", repo.replace('_', "-"))
        );
    }
    let missing = ask("hgraph", FIRST, &head);
    let outside = ask("../hgl_std", FIRST, &head);
    for (b, why) in [
        (missing, "missing installed placement recipe"),
        (outside, "invalid repository"),
    ] {
        let found = site.worker.placement_data(site.h.as_ref(), &b).await;
        let found = found.err().unwrap().to_string();
        assert!(found.starts_with(why), "{found}");
    }
}

crate::integration_items! {
    #[cfg(feature = "integration")]
    #[path = "../../../../integration/execution/mod.rs"]
    mod execution;
}
