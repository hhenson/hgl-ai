//! Whether a release pass that the journal kept still counts (hgl-ai#8336). An override
//! `fresh` of a test run or of a build writes `replaced` on the work that it takes the place
//! of, at any time. The coordinator then refuses the run as proof, so no Ready may state it.
//! The rule is the coordinator's (`stands` in
//! units/coordinator/src/dispatch/routing/tested.rs), also that a record which has gone says
//! nothing.
//!
//! No fence of another retry is looked for. The tester lets one run of a placed Ready state a
//! result or be fenced (`claim_ready` in units/tester/src/service/ready.rs), and names another
//! only once this one is replaced, which its own record then says.
use crate::{job::build_id, note_send::Pass};
use anyhow::Result;
use serde_json::Value;

const RUNS: &str = "doc.tester.run.";
const BUILDS: &str = "doc.builder.build.";

/// Why `pass` counts no more, if so. `read` gives a document by its name, null where there is
/// none.
pub(crate) async fn replaced(
    read: impl AsyncFn(String) -> Result<Value>,
    pass: &Pass,
) -> Result<Option<String>> {
    let run = record(&read, RUNS, Some(&pass.run)).await?;
    if taken_back(&run) {
        return Ok(Some(told("test run", &pass.run, &run)));
    }
    if let Some(why) = build_replaced(&read, Some(&pass.build)).await? {
        return Ok(Some(why));
    }
    // The run whose result this one states. A `fresh` of either is written there alone.
    let Some(from) = run["reused"]["from"].as_str().or(pass.from.as_deref()) else {
        return Ok(None);
    };
    let leader = record(&read, RUNS, Some(from)).await?;
    if taken_back(&leader) {
        return Ok(Some(told("test run", from, &leader)));
    }
    build_replaced(&read, leader["build"].as_str()).await
}

/// The tester fences a run whose build has to be made again.
fn taken_back(run: &Value) -> bool {
    !run["replaced"].is_null() || run["ready_rebuild"] == true
}

/// The same for a build and the one whose work it states. A fence replaces that one for its
/// own ask alone: what another ask made from it stands.
async fn build_replaced(
    read: &impl AsyncFn(String) -> Result<Value>,
    id: Option<&str>,
) -> Result<Option<String>> {
    let build = record(read, BUILDS, id).await?;
    if !build["replaced"].is_null() {
        return Ok(Some(told("build", id.unwrap_or_default(), &build)));
    }
    let Some(from) = build["reused"]["from"].as_str() else {
        return Ok(None);
    };
    let maker = record(read, BUILDS, Some(from)).await?;
    let link = &maker["replaced"];
    let fence = link["ready_run"].is_string() && link["override"].is_null();
    let ask = |b: &Value| {
        let request = &b["asked"]["request"];
        [&request["env"]["id"], &request["body"]["id"]].map(Value::clone)
    };
    let stands = link.is_null() || fence && ask(&build) != ask(&maker);
    Ok((!stands).then(|| told("build", from, &maker)))
}

async fn record(
    read: &impl AsyncFn(String) -> Result<Value>,
    prefix: &str,
    id: Option<&str>,
) -> Result<Value> {
    match id.filter(|id| build_id(id)) {
        Some(id) => read(format!("{prefix}{id}")).await,
        None => Ok(Value::Null),
    }
}

fn told(what: &str, id: &str, record: &Value) -> String {
    match record["replaced"]["by"].as_str().filter(|by| build_id(by)) {
        Some(by) => format!("{what} {id} was replaced by {by}"),
        None => format!("{what} {id} was replaced"),
    }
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
        let ask = |id: &str| json!({"request":{"env":{"id":id},"body":{"id":"b"}}});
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

        // A fence is of its own ask alone.
        for (asked, stands) in [("evt-a", false), ("evt-b", true)] {
            let mut build = from(MAKER);
            build["asked"] = ask(asked);
            let maker = json!({"asked":ask("evt-a"),"replaced":{"by":NEW,"ready_run":RUN}});
            let why = why(none(), none(), build, maker).await;
            assert_eq!(why.is_none(), stands, "{asked}: {why:?}");
        }
    }

    #[tokio::test]
    async fn a_record_that_cannot_be_read_is_no_word_that_the_pass_counts() {
        let read = async |_: String| anyhow::bail!("away");
        assert!(replaced(read, &pass(None)).await.is_err());
    }
}
