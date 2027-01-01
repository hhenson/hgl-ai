//! Whether a release pass that the journal kept still counts (hgl-ai#8336). An override
//! `fresh` of a test run or of a build writes `replaced` on the work that it takes the place
//! of, at any time. The coordinator then refuses the run as proof, so no Ready may state it.
//! As there, a record which has gone says nothing.
//!
//! Roles judges less finely than the coordinator: a build also counts no more where its source
//! was replaced for another ask alone. That costs a build at most, and no Ready goes out that
//! the coordinator would refuse for it.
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
    // Each record is judged before the next is read: one that cannot be read hides no
    // replacement that is known. So the pass's own two come before their sources.
    let (run, why) = look(&read, RUNS, Some(&pass.run)).await?;
    if why.is_some() {
        return Ok(why);
    }
    let (build, why) = look(&read, BUILDS, Some(&pass.build)).await?;
    if why.is_some() {
        return Ok(why);
    }
    // The run whose result this one states. A `fresh` of either is written there alone.
    let from = run["reused"]["from"].as_str().or(pass.from.as_deref());
    let (leader, why) = look(&read, RUNS, from).await?;
    if why.is_some() {
        return Ok(why);
    }
    let (lent, why) = look(&read, BUILDS, leader["build"].as_str()).await?;
    if why.is_some() {
        return Ok(why);
    }
    for build in [build, lent] {
        let (_, why) = look(&read, BUILDS, build["reused"]["from"].as_str()).await?;
        if why.is_some() {
            return Ok(why);
        }
    }
    Ok(None)
}

/// The record `id`, and why it counts no more, if so. Null where there is none.
async fn look(
    read: &impl AsyncFn(String) -> Result<Value>,
    prefix: &str,
    id: Option<&str>,
) -> Result<(Value, Option<String>)> {
    let Some(id) = id.filter(|id| build_id(id)) else {
        return Ok((Value::Null, None));
    };
    let record = read(format!("{prefix}{id}")).await?;
    // The tester fences a run whose build has to be made again.
    if record["replaced"].is_null() && record["ready_rebuild"] != true {
        return Ok((record, None));
    }
    let what = if prefix == RUNS { "test run" } else { "build" };
    let by = record["replaced"]["by"].as_str().filter(|by| build_id(by));
    let by = by.map(|by| format!(" by {by}")).unwrap_or_default();
    let why = format!("{what} {id} was replaced{by}");
    Ok((record, Some(why)))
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

        // So is a source that the tester's fence replaced, for whichever ask.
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
    async fn a_record_that_cannot_be_read_is_no_word_that_the_pass_counts() {
        let read = async |_: String| anyhow::bail!("away");
        assert!(replaced(read, &pass(None)).await.is_err());
    }
}
