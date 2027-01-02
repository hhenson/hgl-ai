//! `req.lander.check-rules` through the service, by the recipe on a real `main` (hgl-ai#7674).
use super::repository::{ONLY, change, set_up, with_text};
use super::*;

const BUILD: &str = "repo='demo'\nunit='repository'\n[[step]]\nname='build'\nrun='cargo build'\n";

fn unit_build(unit: &str) -> String {
    format!("repo='demo'\nunit='{unit}'\n[[step]]\nname='build'\nrun='cargo build'\n")
}

async fn refs(ws: &GitWorkspace) -> Result<String> {
    ws.run_checked(&["for-each-ref"], None, None).await
}

/// `main` with this recipe.
async fn lands(ws: &GitWorkspace, recipe: &str) -> Result<()> {
    lands_at(ws, "recipe.toml", recipe).await
}

async fn lands_at(ws: &GitWorkspace, path: &str, text: &str) -> Result<()> {
    let main = ws.resolve_commit(MAIN).await?;
    let next = with_text(ws, &main, path, text).await?;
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

/// A file that is too large to be read is unknown for the target that runs it alone.
#[tokio::test]
async fn an_unreadable_file_hides_no_fault_of_another_target() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let ws = rig.primary.clone();
    lands(&ws, BUILD).await?;
    for unit in ["one", "two"] {
        lands_at(&ws, &format!("units/{unit}/unit.toml"), "").await?;
        let large = "#".repeat((1 << 20) + 1);
        lands_at(&ws, &format!("units/{unit}/pack.sh"), &large).await?;
    }
    let pack =
        "repo='demo'\nunit='one'\n[[step]]\nname='compile'\nrun='sh pack.sh'\nparser='cargo'\n";
    lands_at(&ws, "units/one/recipe.toml", pack).await?;
    lands_at(&ws, "units/two/recipe.toml", &unit_build("two")).await?;
    let rows = "[github.gate.demo.units]\none={verdicts=['linux-x86_64']}\n\
                two={verdicts=['linux-x86_64']}\n";
    let (fleet, _hub) = set_up(rig, rows, Work::Pass).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let entry =
        json!({"at_once":1,"length":2,"keep_seconds":60,"timeout_seconds":60,"checks":false});
    let proposed = json!({"lander":{
        "compile_ahead":{"demo":entry},"train_repositories":{"demo":true},
    }});
    let row = check(&fleet, json!({}), proposed).await?;
    let why = "compile_ahead with full proof needs a test executable producer in the landed \
               plan (two on linux-x86_64)";
    assert_eq!(row["introduced"], json!([why]), "{row}");
    let unknown = row["unavailable"].as_array().unwrap();
    assert_eq!(unknown.len(), 1, "{row}");
    let start = "Cannot read the landed plan for the compile_ahead entry (one on linux-x86_64): \
                 pack.sh: ";
    assert!(unknown[0].as_str().unwrap().starts_with(start), "{row}");
    running.stop().await?;
    Ok(())
}

/// Targets are read in bounded groups past the 8 MiB Git batch limit, and unused scripts
/// are never read.
#[tokio::test]
async fn bounded_groups_handle_more_than_one_batch_of_large_recipes() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let ws = rig.primary.clone();
    lands(&ws, BUILD).await?;
    let pad = "#".repeat(950 * 1024);
    let oversized_unused = "#".repeat((1 << 20) + 1);
    let mut rows = String::from("[github.gate.demo.units]\n");
    for i in 0..9 {
        let unit = format!("u{i}");
        lands_at(&ws, &format!("units/{unit}/unit.toml"), "").await?;
        let recipe = if i == 8 {
            format!("{pad}\n{}", unit_build(&unit))
        } else {
            format!(
                "{pad}\nrepo='demo'\nunit='{unit}'\n\
                 [[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n"
            )
        };
        lands_at(&ws, &format!("units/{unit}/recipe.toml"), &recipe).await?;
        lands_at(&ws, &format!("units/{unit}/pack.sh"), &oversized_unused).await?;
        rows += &format!("{unit}={{verdicts=['linux-x86_64']}}\n");
    }
    let (fleet, _hub) = set_up(rig, &rows, Work::Pass).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let entry =
        json!({"at_once":1,"length":2,"keep_seconds":60,"timeout_seconds":60,"checks":false});
    let proposed = json!({"lander":{
        "compile_ahead":{"demo":entry},"train_repositories":{"demo":true},
    }});
    let row = check(&fleet, json!({}), proposed).await?;
    let why = "compile_ahead with full proof needs a test executable producer in the landed \
               plan (u8 on linux-x86_64)";
    assert_eq!(row["introduced"], json!([why]), "{row}");
    assert_eq!(row["unavailable"], json!([]), "{row}");
    running.stop().await?;
    Ok(())
}

/// `compile_ahead.<repo>.checks` requires `[lander].judge_repository` even when the landed
/// recipe defines all four `checks-*` steps, and reloads live from the host file.
#[tokio::test]
async fn judge_repository_exempts_built_in_checks_from_the_landed_recipe() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let ws = rig.primary.clone();
    let suites = format!("{BUILD}compile='suites'\n");
    let mut with_checks = suites.clone();
    for name in [
        "checks-change",
        "checks-contracts",
        "checks-units",
        "checks-literals",
    ] {
        with_checks += &format!("[[step]]\nname='{name}'\nrun='sh {name}.sh'\ncompile='check'\n");
    }
    lands(&ws, &with_checks).await?;
    let (fleet, _hub) = set_up(rig, ONLY, Work::Pass).await?;
    let file = fleet.dir.path().join("host.toml");
    let base = std::fs::read_to_string(&file)?;
    std::fs::write(&file, format!("{base}train_repositories=['demo']\n"))?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let entry = |checks: bool| {
        json!({"lander":{"compile_ahead":{"demo":{
            "at_once":1,"length":2,"keep_seconds":60,"timeout_seconds":60,"checks":checks,
        }}}})
    };
    let row = check(&fleet, entry(false), entry(true)).await?;
    let why = "compile_ahead with checks requires [lander].judge_repository";
    assert_eq!(row["introduced"], json!([why]), "{row}");

    lands(&ws, &suites).await?;
    std::fs::write(
        &file,
        format!("{base}train_repositories=['demo']\njudge_repository='demo'\n"),
    )?;
    let row = check(&fleet, entry(false), entry(true)).await?;
    for list in ["existing", "introduced", "resolved", "unavailable"] {
        assert_eq!(row[list], json!([]), "{row}");
    }
    running.stop().await?;
    Ok(())
}

/// Recipe ownership (`repo`, `unit`) is checked, and reviewed fallback plans apply only to
/// `[lander].judge_repository` (and areas).
#[tokio::test]
async fn recipe_ownership_and_reviewed_fallback_match_builder_and_forge() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let ws = rig.primary.clone();
    // Point 3: wrong repo in root recipe.
    lands(
        &ws,
        "repo='other'\nunit='repository'\n[[step]]\nname='build'\nrun='cargo build'\n",
    )
    .await?;
    let (fleet, _hub) = set_up(rig, ONLY, Work::Pass).await?;
    let file = fleet.dir.path().join("host.toml");
    let base = std::fs::read_to_string(&file)?;
    std::fs::write(&file, format!("{base}train_repositories=['demo']\n"))?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let group = json!({"lander":{"group_proof":{"demo":"compile"}}});
    let row = check(&fleet, json!({}), group.clone()).await?;
    let why = "group_proof compile needs a valid compile plan in the landed recipe: \
               the recipe names another repository";
    assert_eq!(row["introduced"], json!([why]), "{row}");

    // Point 4: missing unit `web` with a reviewed plan is refused outside judge_repository
    // and accepted once `judge_repository = 'demo'` is set.
    let web_plan = "repo='demo'\nunit='web'\n[[step]]\nname='build'\nrun='cargo build'\n";
    lands_at(&ws, "units/builder/plans/demo/web/recipe.toml", web_plan).await?;
    let landing = fleet.dir.path().join("landing.toml");
    std::fs::write(
        &landing,
        "[landing]\noverriders=[]\n[github.gate.demo.units.web]\nverdicts=['linux-x86_64']\n",
    )?;
    let row = check(&fleet, json!({}), group.clone()).await?;
    let missing = "group_proof compile needs a valid compile plan in the landed recipe: \
                   recipe.toml is missing";
    assert_eq!(row["introduced"], json!([missing]), "{row}");

    std::fs::write(
        &file,
        format!("{base}train_repositories=['demo']\njudge_repository='demo'\n"),
    )?;
    let row = check(&fleet, json!({}), group).await?;
    for list in ["existing", "introduced", "resolved", "unavailable"] {
        assert_eq!(row[list], json!([]), "{row}");
    }
    running.stop().await?;
    Ok(())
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
