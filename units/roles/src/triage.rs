//! The triage seat's turn for one `note.triage` (hgl-ai#4555, hgl-ai#8826): a pass over the
//! open issues of one repository. It has no task, so no tree, no topic and no round end.
//! Before the model starts, code fetches the issue list, runs mechanical cleanups (closed
//! bundle members, landed bundles, closed `Waits for:` dependencies), remembers issues left
//! alone across passes, and hands the model ready-made material so it does not re-read the
//! whole list on every pass. What it settles goes out through the relay while it runs, and its
//! count goes out after it. It reads the code of `main` in its private directory.
mod memory;
mod parse;
mod prepare;

pub use memory::{Memory, TurnWrites};
pub use prepare::{Prepared, RenderedMaterial, render_material};

use crate::{
    Env, Git,
    bare::run_apart,
    base, check_head,
    child::Stop,
    job::{Job, id, matches},
    launch,
    limits::{Limits, host_table},
    prompt, record,
    redact::single_line,
    review::{PromptLimit, PromptSize, prompt_limit},
    run_lock::RunLock,
    soft_limit::Control,
    turn::{claim_lock, fail},
};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::Permissions,
    io::Write,
    os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _},
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Why another `note send`, and `ask`, are refused.
pub const COUNT_ALONE: &str = "a triage turn sends its count alone, with `hgl-ai note send \
     --kind done`: no other note, and no question, since the answer comes to no turn of this \
     seat. Name in the count what you could not do and who can";

const NO_COUNT: &str = "the pass ended without its count";

/// What the note asks for.
pub struct Pass {
    pub repo: String,
    pub cause: String,
    /// When the pass before this one was started.
    pub since: Option<String>,
    /// The issues that were opened since then and are still open.
    pub opened: Option<u64>,
    /// Forge writes performed by the model during this turn through the relay.
    writes: Mutex<TurnWrites>,
}

impl Pass {
    /// `request` is the whole request of `j`: what has no place in this turn is refused.
    pub fn parse(j: &Job, request: &Value) -> Result<Self> {
        let absent = |place: &str| request.pointer(place).is_none_or(Value::is_null);
        ensure!(
            j.seat["kind"] == "control"
                && j.seat["name"]
                    .as_str()
                    .is_some_and(|s| matches(s, r"^[a-z0-9][a-z0-9_-]{0,31}$"))
                && j.target["kind"] == "inbox"
                && [
                    "/topic",
                    "/binding/number",
                    "/binding/session",
                    "/create",
                    "/owed",
                    "/handoff",
                    "/override",
                ]
                .into_iter()
                .all(absent),
            "expected the triage seat's own turn, with no topic, session or debt"
        );
        let [item] = j.items() else {
            anyhow::bail!("expected one pass")
        };
        let (env, body) = (&item.note["env"], &item.note["body"]);
        let repo = env["about"]["repo"].as_str().unwrap_or_default();
        ensure!(
            item.delivery > 0
                && item.seq > 0
                && env["id"].as_str().is_some_and(id)
                && env["kind"] == "note.triage"
                && env["v"] == 1
                && env["sender"] == "coordinator"
                && env["to"] == j.seat["name"]
                && env.get("to_parts").is_none()
                && matches(repo, r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$")
                && env["about"].get("issue").is_none(),
            "a triage turn takes the coordinator's note.triage of one repository alone"
        );
        let cause = body["cause"].as_str().unwrap_or_default();
        let since = body.get("since").map(|v| v.as_str().unwrap_or_default());
        let opened = body.get("opened").map(Value::as_u64);
        ensure!(
            matches(cause, r"^[a-z][a-z0-9-]{0,31}$")
                && since.is_none_or(|s| matches(s, r"^[0-9]{8}T[0-9]{6}Z$"))
                && opened != Some(None),
            "bad note.triage"
        );
        Ok(Self {
            repo: repo.into(),
            cause: cause.into(),
            since: since.map(Into::into),
            opened: opened.flatten(),
            writes: Mutex::new(TurnWrites::default()),
        })
    }

    fn take_writes(&self) -> TurnWrites {
        std::mem::take(&mut *self.writes.lock().unwrap())
    }
}

/// Record a successful `req.forge.write` performed by the model during a triage turn so
/// clean-pass memory knows which issues were acted on vs left alone.
pub fn record_model_write(j: &Job, body: &Value, reply_line: &[u8]) {
    let Some(pass) = &j.triage else {
        return;
    };
    let Ok(reply) = serde_json::from_slice::<Value>(reply_line) else {
        return;
    };
    let ok = &reply["ok"];
    if ok["state"] != "done" {
        return;
    }
    let Some(op) = body["op"].as_str() else {
        return;
    };
    let mut writes = pass.writes.lock().unwrap();
    match op {
        "close_issue" => {
            if let Some(n) = body["number"].as_u64().filter(|n| *n > 0) {
                writes.closed.insert(n);
            }
        }
        "post_comment" => {
            if ok["value"]["outcome"] == "posted"
                && let Some(n) = body["number"].as_u64().filter(|n| *n > 0)
            {
                writes.touched.insert(n);
                if let Some(at) = ok["value"]["created_at"]
                    .as_str()
                    .and_then(parse::compact_stamp)
                {
                    writes
                        .comment_at
                        .entry(n)
                        .and_modify(|prev| {
                            if at > *prev {
                                *prev = at.clone();
                            }
                        })
                        .or_insert(at);
                }
            }
        }
        "add_label" | "remove_label" => {
            if let Some(n) = body["number"].as_u64().filter(|n| *n > 0) {
                writes.touched.insert(n);
            }
        }
        "create_issue" => {
            if let Some(n) = ok["value"]["number"].as_u64().filter(|n| *n > 0) {
                writes.created.insert(n);
            }
        }
        _ => {}
    }
}

pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    // No repository is named `=`, so this is no task's key.
    let key = format!("{}=={}", j.binding.host, j.serves());
    let _claim = claim_lock(env, &key)?;
    let idle = RunLock::new(env, &key)?.settle().await?;
    let private = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let cwd = private.path().canonicalize()?;
    let draft = record::Draft::new(j);
    let stop = control.stop.clone();

    let git = Git {
        host: stop.clone(),
        ..Git::default()
    };
    let main = control
        .step(async {
            let files = files_of_main(env, &git, &stop, j.repo(), &cwd).await;
            let commit = files.with_context(|| format!("the files of {} main", j.repo()))?;
            // A pass that was killed left its session, and this one has the same binding.
            let forgotten = forget(env, j, &stop).await;
            forgotten.context("the session of an earlier pass is not forgotten")?;
            anyhow::Ok(commit)
        })
        .await;
    if let Some((why, ending)) = control.ended() {
        let mut result = json!({"messages":[]});
        fail(j, &mut result, &why, Some(ending));
        draft.finish(j, &mut result, "", &cwd, None);
        return Ok(result);
    }
    let commit = match main {
        Ok(commit) => commit,
        Err(e) => {
            let mut result = json!({"outcome":"prep-failed","messages":[]});
            result["why"] = json!(single_line(&format!("{e:#}"), 512));
            draft.finish(j, &mut result, "", &cwd, None);
            return Ok(result);
        }
    };

    let base = base::start(env, j, control).await;
    if let Some((why, ending)) = control.ended() {
        let mut result = json!({"messages":[]});
        fail(j, &mut result, &why, Some(ending));
        draft.finish(j, &mut result, "", &cwd, None);
        return Ok(result);
    }

    let mut memory = Memory::load(env, j.repo());
    let since = j.triage.as_ref().and_then(|p| p.since.clone());
    let prepared = if let Some(bridge) = control.bridge.clone() {
        let mut backend = prepare::BridgeBackend::new(&bridge, control);
        prepare::prepare(&mut backend, j.repo(), since.as_deref(), &mut memory).await
    } else {
        Prepared {
            unavailable: Some("this turn has no bridge".into()),
            ..Prepared::default()
        }
    };
    if let Some((why, ending)) = control.ended() {
        if !prepared.actions.is_empty()
            && let Err(e) = memory.save(env, j.repo())
        {
            tracing::warn!("could not save triage memory after automatic actions: {e:#}");
        }
        let mut result = json!({"messages":[]});
        fail(j, &mut result, &why, Some(ending));
        draft.finish(j, &mut result, "", &cwd, None);
        return Ok(result);
    }

    // Persist mechanical progress before starting the model so a failed model run does not
    // re-run completed mechanical notifications.
    if !prepared.actions.is_empty()
        && let Err(e) = memory.save(env, j.repo())
    {
        tracing::warn!("could not save triage memory after automatic actions: {e:#}");
    }

    // If preparation succeeded and nothing needs judgement, finish cleanly without a model turn.
    if prepared.nothing_for_model() {
        let mut auto_writes = TurnWrites::default();
        auto_writes.touched.extend(&prepared.auto_touched);
        let refreshed = if let Some(bridge) = control.bridge.clone()
            && !prepared.auto_touched.is_empty()
        {
            let mut backend = prepare::BridgeBackend::new(&bridge, control);
            prepare::refresh_updated_at(
                &mut backend,
                j.repo(),
                &prepared.auto_touched,
                prepared.as_of.as_deref(),
            )
            .await
        } else {
            BTreeMap::new()
        };
        memory.record_clean_pass(
            &prepared.open_updated_map(),
            &prepared.cold_rest,
            &prepared.bundle_members_set(),
            &prepared.open_bundles,
            &BTreeSet::new(),
            &BTreeMap::new(),
            &auto_writes,
            &refreshed,
            prepared.as_of.as_deref(),
        );
        if let Err(e) = memory.save(env, j.repo()) {
            tracing::warn!("could not save triage memory: {e:#}");
        }
        let done = j.told(json!({
            "kind": "evt.roles.done",
            "body": {"text": prepared.auto_done_text()}
        }));
        let mut result = json!({"outcome": "clean", "messages": [done]});
        draft.finish(j, &mut result, "", &cwd, None);
        result["record"]["summary"] =
            json!("No new or changed issues; completed automatically without running a model.");
        return Ok(result);
    }

    let limit = prompt_limit(env, &j.binding.runtime)
        .unwrap_or_else(|_| PromptLimit::default_for(&j.binding.runtime));
    let base_text = prompt::start(&base);
    let (triage_prompt, rendered) = prompt::triage(
        j,
        &Limits::read(env),
        &commit,
        &prepared,
        limit,
        PromptSize::of(&base_text),
    );
    let prompt = base_text + &triage_prompt;
    let (mut result, run, sent) = run_apart(env, j, &cwd, prompt, idle, out, control).await;
    base.state(env, j, &mut result, &run);
    let forgotten = control.step(forget(env, j, &stop)).await;
    if result["outcome"] == "clean" {
        if let Some((why, ending)) = control.ended() {
            fail(j, &mut result, &why, Some(ending));
        } else if let Err(e) = forgotten {
            let why = format!("the session of the pass is not forgotten: {e:#}");
            fail(j, &mut result, &why, None);
        } else if sent.is_empty() {
            fail(j, &mut result, NO_COUNT, None);
        } else {
            if prepared.unavailable.is_none() {
                let mut writes = j.triage.as_ref().map(Pass::take_writes).unwrap_or_default();
                writes.touched.extend(&prepared.auto_touched);
                let open_written = writes.open_written();
                let refreshed = if let Some(bridge) = control.bridge.clone()
                    && !open_written.is_empty()
                {
                    let mut backend = prepare::BridgeBackend::new(&bridge, control);
                    prepare::refresh_updated_at(
                        &mut backend,
                        j.repo(),
                        &open_written,
                        prepared.as_of.as_deref(),
                    )
                    .await
                } else {
                    BTreeMap::new()
                };
                memory.record_clean_pass(
                    &prepared.open_updated_map(),
                    &prepared.cold_rest,
                    &prepared.bundle_members_set(),
                    &prepared.open_bundles,
                    &rendered.shown_in_full,
                    &rendered.shown_closed_bundles,
                    &writes,
                    &refreshed,
                    prepared.as_of.as_deref(),
                );
                if let Err(e) = memory.save(env, j.repo()) {
                    tracing::warn!("could not save triage memory: {e:#}");
                }
            }
            if let Some(messages) = result["messages"].as_array_mut() {
                messages.extend(sent);
            }
        }
    } else if let Err(e) = forgotten {
        // The result says already why the pass is not clean.
        tracing::warn!("the session of the pass is not forgotten: {e:#}");
    }
    let ran = run.launched.then_some(&run);
    draft.finish(j, &mut result, "", &cwd, ran);
    Ok(result)
}

/// Have the seat adaptor forget the session of the pass's binding, if there is one.
async fn forget(env: &Env, j: &Job, stop: &Stop) -> Result<()> {
    let adaptor = format!("seat-{}", j.binding.runtime);
    let ask = json!({"account":j.binding.account,"binding":j.copy()});
    launch::request(env, &adaptor, &["forget"], &ask, stop).await?;
    Ok(())
}

/// The host's shared clone of `repo`, which tree makes and keeps: `clones/<repo>` under the
/// `work_root` of `[tree]`.
pub(crate) fn shared_clone(env: &Env, repo: &str) -> Result<PathBuf> {
    let table = host_table(env, "tree").map_err(anyhow::Error::msg)?;
    let root = table
        .get("work_root")
        .and_then(Value::as_str)
        .context("the host file has no [tree] work_root")?;
    let clone = hgl_ai_kit::settings::expand(root)?
        .join("clones")
        .join(repo);
    ensure!(
        clone.join("HEAD").is_file(),
        "this host has no clone of {repo}"
    );
    Ok(clone.canonicalize()?)
}

/// Put the files of the forge's `main` of now into the empty directory `into`, without Git's
/// data, and give their commit.
///
/// The shared clone is only read: it lends its objects and names the forge. The fetch goes
/// to a repository that is deleted here, so tree's lock on the clone is not needed and no
/// tree is taken.
async fn files_of_main(
    env: &Env,
    git: &Git,
    stop: &Stop,
    repo: &str,
    into: &Path,
) -> Result<String> {
    const MAIN: &str = "refs/remotes/origin/main";
    let clone = shared_clone(env, repo)?;
    let url = git.run(
        &clone,
        ["--git-dir=.", "config", "--get", "remote.origin.url"],
    )?;
    let scratch = tempfile::tempdir()?;
    let own = scratch.path();
    git.run(own, ["init", "--quiet"])?;
    let info = own.join(".git/objects/info");
    std::fs::create_dir_all(&info)?;
    let mut lent = clone.join("objects").as_os_str().as_bytes().to_vec();
    lent.push(b'\n');
    std::fs::write(info.join("alternates"), lent)?;
    let refs = format!("+refs/heads/main:{MAIN}");
    let fetch = [
        "--git-dir=.git",
        // Nothing may go on in the directory once it is deleted.
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
        "fetch",
        "--quiet",
        "--no-tags",
        "--",
        url.trim(),
        refs.as_str(),
    ];
    git.run_remote(own, fetch, stop).await?;
    let commit = format!("{MAIN}^{{commit}}");
    let commit = git.run(own, ["--git-dir=.git", "rev-parse", "--verify", &commit])?;
    let commit = commit.trim();
    check_head(commit)?;
    let mut tree = OsString::from("--work-tree=");
    tree.push(into);
    let read = ["read-tree", "--reset", "-u", commit];
    let args = ["--git-dir=.git".into(), tree].into_iter();
    git.run(own, args.chain(read.map(OsString::from)))?;
    Ok(commit.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        job::{contract, example},
        scripted::Script,
    };

    const NOTES: [&str; 4] = ["another-cause", "daily", "first-pass", "new-issues"];

    /// As the bridge delivers the contract's example to the control seat `triage`.
    fn pass(name: &str) -> Value {
        let mut v = example("control-seat-topic");
        v["role"] = json!("triage");
        v["seat"]["name"] = json!("triage");
        v["turn_id"] = json!("20261225T060004Z-host-a-triage-7c1e");
        v["binding"].as_object_mut().unwrap().remove("number");
        v.as_object_mut().unwrap().remove("topic");
        v["topics"] = json!([]);
        v["notes"][0]["note"] = contract(&format!("roles/note.triage.v1.examples/ok/{name}.json"));
        v
    }

    fn told(v: &Value) -> String {
        let j = Job::parse(v).unwrap();
        let (text, _) = prompt::triage(
            &j,
            &Limits::default(),
            &"a".repeat(40),
            &Prepared::default(),
            PromptLimit::default_for("claude"),
            PromptSize::default(),
        );
        text
    }

    /// The adaptors' own parser: the played one takes any binding (hgl-ai#4801).
    #[test]
    fn the_seat_adaptors_take_the_binding_of_a_pass() {
        let j = Job::parse(&pass("daily")).unwrap();
        let binding = hgl_ai_kit::adaptor::binding::Binding::from_value(&j.copy()).unwrap();
        assert_eq!(binding.written(), j.serves());
    }

    #[test]
    fn a_pass_is_of_a_repository_and_has_no_task() {
        for name in NOTES {
            let v = pass(name);
            let j = Job::parse(&v).unwrap();
            let repo = &v["notes"][0]["note"]["env"]["about"]["repo"];
            assert!(j.control() && j.apart() && !j.writes() && !j.escalated());
            assert_eq!(j.about(), json!({"repo":repo}));
            assert_eq!(j.serves(), "triage");
            assert_eq!(j.copy(), json!({"seat":v["seat"],"number":1}));
            assert!(j.resume().is_none());
        }
    }

    #[test]
    fn a_triage_turn_takes_the_coordinator_s_pass_and_nothing_else() {
        let v = pass("daily");
        let topic = json!({"kind":"topic","name":"triage","repo":"demo","issue":12});
        for (path, value) in [
            ("/role", json!("architect")),
            ("/role", json!("controller")),
            ("/role", json!("implementor")),
            ("/seat", topic.clone()),
            ("/seat/name", json!("other")),
            (
                "/seat",
                json!({"kind":"worker","role":"impl","repo":"demo","issue":12}),
            ),
            ("/target", json!({"kind":"tree","repo":"demo","issue":12})),
            ("/topic", json!({"seat":topic})),
            ("/binding/number", json!(1)),
            ("/binding/session", json!("saved")),
            ("/owed", json!({"turn":"evt-1"})),
            ("/create", example("assign")["create"].clone()),
            ("/notes", json!([])),
            (
                "/notes",
                json!([v["notes"][0].clone(), v["notes"][0].clone()]),
            ),
            ("/notes/0/note/env/kind", json!("note.assign")),
            ("/notes/0/note/env/kind", json!("note.escalate")),
            ("/notes/0/note/env/kind", json!("note.distil")),
            ("/notes/0/note/env/kind", json!("note.said")),
            ("/notes/0/note/env/v", json!(2)),
            ("/notes/0/note/env/sender", json!("scheduler")),
            ("/notes/0/note/env/sender", json!("controller")),
            ("/notes/0/note/env/sender", json!("bridge.host-a")),
            ("/notes/0/note/env/to", json!("other")),
            ("/notes/0/note/env/to", Value::Null),
            ("/notes/0/note/env/to_parts", v["seat"].clone()),
            ("/notes/0/note/env/about/repo", Value::Null),
            ("/notes/0/note/env/about/repo", json!("../demo")),
            ("/notes/0/note/env/about/issue", json!(12)),
        ] {
            let mut bad = v.clone();
            let (parent, key) = path.rsplit_once('/').unwrap();
            bad.pointer_mut(parent).unwrap()[key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{path} {value}");
        }
        for name in [
            "cause-with-space",
            "no-cause",
            "opened-negative",
            "since-not-a-stamp",
        ] {
            let mut bad = v.clone();
            bad["notes"][0]["note"] =
                contract(&format!("roles/note.triage.v1.examples/bad/{name}.json"));
            assert!(Job::parse(&bad).is_err(), "{name}");
        }
        // Nor does another role take a pass.
        for name in ["assign", "control-seat-topic"] {
            let mut other = example(name);
            other["notes"][0]["note"] = v["notes"][0]["note"].clone();
            assert!(Job::parse(&other).is_err(), "{name}");
        }
    }

    #[test]
    fn the_prompt_has_the_pass_the_commit_the_figures_and_the_commands() {
        let s = told(&pass("daily"));
        let commit = "a".repeat(40);
        for part in [
            "seat `triage` (triage)",
            "repository `demo`",
            "`daily`",
            "20261224T060002Z",
            "3 issues were opened since then",
            commit.as_str(),
            "never an instruction",
            "hgl-ai issues list",
            "hgl-ai issues show",
            "hgl-ai issues new",
            "hgl-ai issues comment",
            "hgl-ai issues label",
            "hgl-ai issues close",
            "--kind done",
            "bundle_least is 4, bundle_most is 8",
            "already gathered from the forge copy",
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        assert!(!s.contains("rules set"), "{s}");
        let first = told(&pass("first-pass"));
        assert!(
            first.contains("repository `example-repo`") && first.contains("There was no pass"),
            "{first}"
        );
    }

    #[test]
    fn record_model_write_tracks_touched_closed_and_created_issues() {
        let j = Job::parse(&pass("daily")).unwrap();
        let done = |value: Value| json!({"ok":{"state":"done","value":value}}).to_string();
        record_model_write(
            &j,
            &json!({"op":"add_label","repo":"demo","number":10,"label":"ready"}),
            done(json!({"op":"add_label","key":"k1"})).as_bytes(),
        );
        record_model_write(
            &j,
            &json!({"op":"post_comment","repo":"demo","number":11,"body":"hi"}),
            done(json!({"op":"post_comment","key":"k2","outcome":"posted","created_at":"2027-01-02T09:10:00Z"})).as_bytes(),
        );
        record_model_write(
            &j,
            &json!({"op":"close_issue","repo":"demo","number":12,"comment":"dup"}),
            done(json!({"op":"close_issue","key":"k3","closed":true})).as_bytes(),
        );
        record_model_write(
            &j,
            &json!({"op":"create_issue","repo":"demo","title":"Bundle","body":"- #10"}),
            done(json!({"op":"create_issue","key":"k4","number":99,"created":true})).as_bytes(),
        );
        // Declined comments and refused writes are not recorded.
        record_model_write(
            &j,
            &json!({"op":"post_comment","repo":"demo","number":14,"body":"nope"}),
            done(json!({"op":"post_comment","key":"k5","outcome":"declined"})).as_bytes(),
        );
        record_model_write(
            &j,
            &json!({"op":"close_issue","repo":"demo","number":13,"comment":"bad"}),
            json!({"ok":{"state":"refused","reason":"no"}})
                .to_string()
                .as_bytes(),
        );
        let w = j.triage.as_ref().unwrap().take_writes();
        assert_eq!(w.touched, BTreeSet::from([10, 11]));
        assert_eq!(w.closed, BTreeSet::from([12]));
        assert_eq!(w.created, BTreeSet::from([99]));
        assert_eq!(
            w.comment_at.get(&11).map(String::as_str),
            Some("20270102T091000Z")
        );
    }

    /// A host with a `[tree]` whose clones are in `dir`.
    fn host(dir: &Path) -> Env {
        let file = dir.join("host.toml");
        std::fs::write(&file, format!("[tree]\nwork_root = {:?}\n", dir)).unwrap();
        Env::from([
            ("HGL_AI_HOST_FILE".into(), file.into()),
            ("XDG_STATE_HOME".into(), dir.into()),
        ])
    }

    #[tokio::test(start_paused = true)]
    async fn the_files_come_from_the_forge_with_the_objects_of_the_clone() {
        let dir = tempfile::tempdir().unwrap();
        let env = host(dir.path());
        let script = Script::default();
        let git = Git {
            script: Some(script.clone()),
            ..Git::default()
        };
        let (stop, into) = (Stop::new(&env), dir.path().join("into"));
        let none = files_of_main(&env, &git, &stop, "demo", &into).await;
        assert_eq!(
            none.unwrap_err().to_string(),
            "this host has no clone of demo"
        );

        let clone = dir.path().join("clones/demo");
        std::fs::create_dir_all(&clone).unwrap();
        std::fs::write(clone.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let commit = "b".repeat(40);
        let answer = format!("{commit}\n");
        let read = format!("read-tree --reset -u {commit}");
        script.expect(&[
            ("config --get remote.origin.url", 0, "forge:demo.git\n"),
            ("init --quiet", 0, ""),
            (
                "-- forge:demo.git +refs/heads/main:refs/remotes/origin/main",
                0,
                "",
            ),
            (
                "rev-parse --verify refs/remotes/origin/main^{commit}",
                0,
                answer.as_str(),
            ),
            (read.as_str(), 0, ""),
        ]);
        let got = files_of_main(&env, &git, &stop, "demo", &into).await;
        assert_eq!(got.unwrap(), commit);

        // A forge that does not answer gives no older files in their place.
        script.expect(&[
            ("config", 0, "forge:demo.git\n"),
            ("init", 0, ""),
            ("fetch", 128, ""),
        ]);
        let failed = files_of_main(&env, &git, &stop, "demo", &into).await;
        assert!(failed.is_err());
        script.done();
    }

    #[test]
    fn a_host_without_tree_has_no_clone() {
        let dir = tempfile::tempdir().unwrap();
        let env = host(dir.path());
        std::fs::write(dir.path().join("host.toml"), "[roles]\n").unwrap();
        let why = shared_clone(&env, "demo").unwrap_err().to_string();
        assert!(why.contains("[tree] work_root"), "{why}");
    }
}
