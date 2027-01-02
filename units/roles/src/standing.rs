//! Whether a release pass that the journal kept still counts (hgl-ai#8336). An override
//! `fresh` of a test run or of a build writes `replaced` on the work that it takes the place
//! of, at any time. The coordinator then refuses the run as proof, so no Ready may state it.
//! As there, a record which has gone says nothing.
//!
//! Roles uses the shared replacement rule (`hgl_ai_kit::replaced`, hgl-ai#8376, hgl-ai#8786),
//! matching the coordinator and tester: a build whose reused source was fenced
//! (`replaced.ready_run` without `override`) for another ask alone still stands.
//!
//! No fence of another retry is looked for. The tester lets one run of a placed Ready state a
//! result or be fenced (`claim_ready` in units/tester/src/service/ready.rs), and names another
//! only once this one is replaced, which its own record then says.
use crate::{job::build_id, note_send::Pass};
use anyhow::Result;
use hgl_ai_kit::replaced::{self as kit_replaced, Replacement};
use serde_json::Value;

const RUNS: &str = "doc.tester.run.";
const BUILDS: &str = "doc.builder.build.";

/// Why `pass` counts no more, if so. `read` gives a document by its name, null where there is
/// none.
pub(crate) async fn replaced(
    read: impl AsyncFn(String) -> Result<Value>,
    pass: &Pass,
) -> Result<Option<String>> {
    // Each record is judged before the next is read: one that cannot be read hides no
    // replacement that is known. So the pass's own two come before their sources.
    let run = fetch(&read, RUNS, Some(&pass.run)).await?;
    if let Some(found) = kit_replaced::run(&run, None) {
        return Ok(Some(reason("test run", &pass.run, found)));
    }
    let build = fetch(&read, BUILDS, Some(&pass.build)).await?;
    if let Some(found) = kit_replaced::build(&build, None) {
        return Ok(Some(reason("build", &pass.build, found)));
    }
    // The run whose result this one states. A `fresh` of either is written there alone.
    let from = run["reused"]["from"].as_str().or(pass.from.as_deref());
    let leader = fetch(&read, RUNS, from).await?;
    if let Some((id, found)) = from.zip(kit_replaced::run(&run, Some(&leader))) {
        return Ok(Some(reason("test run", id, found)));
    }
    let lent_id = leader["build"].as_str();
    let lent = fetch(&read, BUILDS, lent_id).await?;
    if let Some((id, found)) = lent_id.zip(kit_replaced::build(&lent, None)) {
        return Ok(Some(reason("build", id, found)));
    }
    for build in [build, lent] {
        let maker_id = build["reused"]["from"].as_str();
        let maker = fetch(&read, BUILDS, maker_id).await?;
        if let Some((id, found)) = maker_id.zip(kit_replaced::build(&build, Some(&maker))) {
            return Ok(Some(reason("build", id, found)));
        }
    }
    Ok(None)
}

async fn fetch(
    read: &impl AsyncFn(String) -> Result<Value>,
    prefix: &str,
    id: Option<&str>,
) -> Result<Value> {
    let Some(id) = id.filter(|id| build_id(id)) else {
        return Ok(Value::Null);
    };
    read(format!("{prefix}{id}")).await
}

fn reason(what: &str, id: &str, found: Replacement<'_>) -> String {
    let by = found
        .by()
        .filter(|by| build_id(by))
        .map(|by| format!(" by {by}"))
        .unwrap_or_default();
    format!("{what} {id} was replaced{by}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RUN: &str = "20261218-164000-5d3e7a";
    const LEADER: &str = "20261218-163000-5d3e7b";
    const BUILD: &str = "20261218-162000-5d3e7c";
    const MAKER: &str = "20261218-161000-5d3e7d";
    const NEW: &str = "20261219-161000-5d3e7e";

    fn pass(from: Option<&str>) -> Pass {
        let pass = json!({"head":"a".repeat(40),"run":RUN,"build":BUILD,"from":from,"result":""});
        serde_json::from_value(pass).unwrap()
    }

    async fn why(run: Value, leader: Value, build: Value, maker: Value) -> Option<String> {
        why_of(&pass(None), run, leader, build, maker).await
    }

    async fn why_of(
        pass: &Pass,
        run: Value,
        leader: Value,
        build: Value,
        maker: Value,
    ) -> Option<String> {
        let all = [
            (format!("{RUNS}{RUN}"), run),
            (format!("{RUNS}{LEADER}"), leader),
            (format!("{BUILDS}{BUILD}"), build),
            (format!("{BUILDS}{MAKER}"), maker),
        ];
        let read = async |name: String| {
            let found = all.iter().find(|(key, _)| *key == name);
            Ok(found.unwrap_or_else(|| panic!("read {name}")).1.clone())
        };
        replaced(read, pass).await.unwrap()
    }

    #[tokio::test]
    async fn a_pass_counts_until_its_run_its_build_or_their_source_is_replaced() {
        let none = || Value::Null;
        let gone = || json!({"replaced":{"by":NEW,"override":"evt-1"}});
        let from = |id: &str| json!({"reused":{"from":id}});
        // A record that has gone says nothing.
        assert_eq!(why(none(), none(), none(), none()).await, None);
        assert_eq!(why(from(LEADER), none(), from(MAKER), none()).await, None);

        let run = why(gone(), none(), none(), none()).await.unwrap();
        assert_eq!(run, format!("test run {RUN} was replaced by {NEW}"));
        let fenced = json!({"ready_rebuild":true});
        assert!(why(fenced, none(), none(), none()).await.is_some());
        // A `fresh` of a run that reused a result is written on the run that has it.
        let leader = why(from(LEADER), gone(), none(), none()).await.unwrap();
        assert!(leader.contains(LEADER), "{leader}");
        // The note named it too, where the record of the run has gone.
        let told = pass(Some(LEADER));
        for over in [gone(), json!({"ready_rebuild":true})] {
            let leader = why_of(&told, none(), over, none(), none()).await.unwrap();
            assert!(leader.contains(LEADER), "{leader}");
        }
        assert_eq!(why_of(&told, none(), none(), none(), none()).await, None);
        let build = why(none(), none(), gone(), none()).await.unwrap();
        assert!(build.contains(BUILD), "{build}");
        let maker = why(none(), none(), from(MAKER), gone()).await.unwrap();
        assert!(maker.contains(MAKER), "{maker}");

        // Without complete asks on both records, a fenced source fails closed.
        let fenced = json!({"replaced":{"by":NEW,"ready_run":RUN}});
        assert!(why(none(), none(), from(MAKER), fenced).await.is_some());
    }

    #[tokio::test]
    async fn a_known_replacement_counts_though_a_later_record_cannot_be_read() {
        // The saved run, then the saved build. Every source is away.
        for gone in [format!("{RUNS}{RUN}"), format!("{BUILDS}{BUILD}")] {
            let read = async |name: String| {
                let source = if name.starts_with(RUNS) {
                    LEADER
                } else {
                    MAKER
                };
                let mut record = json!({"reused":{"from":source}});
                if name == gone {
                    record["replaced"] = json!({"by":NEW});
                } else if name.ends_with(source) {
                    anyhow::bail!("away");
                }
                Ok(record)
            };
            let why = replaced(read, &pass(Some(LEADER))).await.unwrap().unwrap();
            assert!(why.ends_with(&format!("replaced by {NEW}")), "{why}");
        }
    }

    #[tokio::test]
    async fn a_source_fenced_for_another_ask_keeps_a_reusing_build() {
        const LENT: &str = "20261218-161500-5d3e7f";
        const OTHER_RUN: &str = "20261218-163500-5d3e70";
        let ask =
            |env: &str, body: &str| json!({"request": {"env": {"id": env}, "body": {"id": body}}});
        let borrower =
            |env: &str, body: &str| json!({"reused": {"from": MAKER}, "asked": ask(env, body)});
        let fenced_maker = json!({
            "asked": ask("ask-a", MAKER),
            "replaced": {"by": NEW, "ready_run": OTHER_RUN},
        });
        let none = Value::Null;

        // A build from another request ask (different env or body id) or from an event stands.
        assert_eq!(
            why(
                none.clone(),
                none.clone(),
                borrower("ask-b", BUILD),
                fenced_maker.clone()
            )
            .await,
            None
        );
        assert_eq!(
            why(
                none.clone(),
                none.clone(),
                borrower("ask-a", BUILD),
                fenced_maker.clone()
            )
            .await,
            None
        );
        let event_build = json!({
            "reused": {"from": MAKER},
            "asked": {"event": {"kind": "evt.lander.landed", "id": "evt-1", "body": {"id": BUILD}}},
        });
        assert_eq!(
            why(
                none.clone(),
                none.clone(),
                event_build,
                fenced_maker.clone()
            )
            .await,
            None
        );

        // The same ask, or a borrower without a complete ask, is replaced.
        let same = why(
            none.clone(),
            none.clone(),
            borrower("ask-a", MAKER),
            fenced_maker.clone(),
        )
        .await
        .unwrap();
        assert_eq!(same, format!("build {MAKER} was replaced by {NEW}"));
        let incomplete =
            json!({"reused": {"from": MAKER}, "asked": {"request": {"env": {"id": "ask-b"}}}});
        assert!(
            why(none.clone(), none.clone(), incomplete, fenced_maker.clone())
                .await
                .is_some()
        );

        // An override, a combined override+ready_run, or a bare replacement still replaces
        // borrowers of another ask.
        for link in [
            json!({"by": NEW, "override": "evt-1"}),
            json!({"by": NEW, "ready_run": OTHER_RUN, "override": "evt-1"}),
            json!({"by": NEW}),
        ] {
            let maker = json!({"asked": ask("ask-a", MAKER), "replaced": link});
            let found = why(none.clone(), none.clone(), borrower("ask-b", BUILD), maker)
                .await
                .unwrap();
            assert_eq!(found, format!("build {MAKER} was replaced by {NEW}"));
        }

        // A fence on the pass's own build replaces it regardless of ask.
        let own_fenced = json!({
            "asked": ask("ask-b", BUILD),
            "replaced": {"by": NEW, "ready_run": RUN},
        });
        let own = why(none.clone(), none.clone(), own_fenced, none.clone())
            .await
            .unwrap();
        assert_eq!(own, format!("build {BUILD} was replaced by {NEW}"));

        // The same source-fence rule holds for the build tested by a reused leader run.
        let with_lent = async |lent: Value, maker: Value| {
            let all = [
                (format!("{RUNS}{RUN}"), json!({"reused": {"from": LEADER}})),
                (format!("{RUNS}{LEADER}"), json!({"build": LENT})),
                (format!("{BUILDS}{BUILD}"), json!({})),
                (format!("{BUILDS}{LENT}"), lent),
                (format!("{BUILDS}{MAKER}"), maker),
            ];
            let read = async |name: String| {
                let found = all.iter().find(|(key, _)| *key == name);
                Ok(found.unwrap_or_else(|| panic!("read {name}")).1.clone())
            };
            replaced(read, &pass(None)).await.unwrap()
        };
        assert_eq!(
            with_lent(borrower("ask-b", LENT), fenced_maker.clone()).await,
            None
        );
        let lent_same = with_lent(borrower("ask-a", MAKER), fenced_maker)
            .await
            .unwrap();
        assert_eq!(lent_same, format!("build {MAKER} was replaced by {NEW}"));
    }

    #[tokio::test]
    async fn a_record_that_cannot_be_read_is_no_word_that_the_pass_counts() {
        let read = async |_: String| anyhow::bail!("away");
        assert!(replaced(read, &pass(None)).await.is_err());
    }
}
