//! `req.lander.check-rules` through the service, by the recipe on a real `main` (hgl-ai#7674).
use super::repository::{ONLY, change, set_up, with_text};
use super::*;

const BUILD: &str = "repo='demo'\n[[step]]\nname='build'\nrun='cargo build'\n";

async fn refs(ws: &GitWorkspace) -> Result<String> {
    ws.run_checked(&["for-each-ref"], None, None).await
}

/// `main` with this recipe.
async fn lands(ws: &GitWorkspace, recipe: &str) -> Result<()> {
    let main = ws.resolve_commit(MAIN).await?;
    let next = with_text(ws, &main, "recipe.toml", recipe).await?;
    ws.run_checked(&["update-ref", MAIN, &next], None, None)
        .await?;
    Ok(())
}

async fn check(fleet: &Fleet, current: Value, proposed: Value) -> Result<Value> {
    let body = json!({"current":current,"proposed":proposed});
    let request = Draft::new("req.lander.check-rules", body);
    let reply = fleet.ask("rules", request).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let value = reply.value.unwrap();
    assert_eq!(value["scope"], json!(["demo"]));
    Ok(value["repositories"][0].clone())
}

#[tokio::test]
async fn a_rules_edit_is_compared_by_the_landed_recipe_and_moves_nothing() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let ws = rig.primary.clone();
    lands(&ws, BUILD).await?;
    let (fleet, hub) = set_up(rig, ONLY, Work::Pass).await?;
    let file = fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&file)?;
    std::fs::write(&file, format!("{text}train_repositories=['demo']\n"))?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let kept = || hub.stored().iter().filter_map(|m| m.decode().ok()).count();
    let (git, mirror) = (refs(&ws).await?, refs(&fleet.rig._mirror).await?);
    let asked = kept();

    let group = json!({"lander":{"group_proof":{"demo":"compile"}}});
    let row = check(&fleet, json!({}), group).await?;
    for list in ["existing", "introduced", "resolved", "unavailable"] {
        assert_eq!(row[list], json!([]), "{row}");
    }
    let entry =
        json!({"at_once":1,"length":2,"keep_seconds":60,"timeout_seconds":60,"checks":false});
    let ahead = json!({"lander":{"compile_ahead":{"demo":entry}}});
    let row = check(&fleet, json!({}), ahead.clone()).await?;
    let why = "compile_ahead with full proof needs a test executable producer in the landed plan";
    assert_eq!(row["introduced"], json!([why]));
    assert_eq!(refs(&ws).await?, git);

    // The next answer follows what has landed since.
    lands(&ws, &format!("{BUILD}compile='suites'\n")).await?;
    let git = refs(&ws).await?;
    let row = check(&fleet, json!({}), ahead.clone()).await?;
    assert_eq!(row["introduced"], json!([]), "{row}");
    assert_eq!(refs(&ws).await?, git);

    ws.run_checked(&["update-ref", "-d", MAIN], None, None)
        .await?;
    let row = check(&fleet, json!({}), ahead).await?;
    let why = "Cannot read the landed plan for the compile_ahead entry: main is absent";
    assert_eq!(row["unavailable"], json!([why]));

    assert_eq!(refs(&fleet.rig._mirror).await?, mirror);
    // The requests alone are new on the streams.
    let new: Vec<_> = hub
        .stored()
        .iter()
        .filter_map(|m| m.decode().ok())
        .collect();
    let others = new.iter().skip(asked);
    let others = others.filter(|m| m.env.kind != "req.lander.check-rules");
    assert_eq!(others.count(), 0);
    assert!(fleet.gates.lock().unwrap().is_empty());
    running.stop().await?;
    Ok(())
}
