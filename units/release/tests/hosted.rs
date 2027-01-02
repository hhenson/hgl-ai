//! The steps of the hosted workflow on a GitHub in memory: the cases of `ci/test-release.sh`. What
//! the workflow's file itself has to hold is checked by `hgl-ai checks units`. Nothing here starts a
//! program, opens a connection or reads a clock.

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    sync::{Arc, Mutex},
};

use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Duration;
use hgl_ai_kit::{
    Clock as _, ScriptedClock,
    adaptor::stamp::sha256_hex,
    command::{Done, WithValue},
    testing::hub_process::OwnedDir,
};
use hgl_ai_release::{
    List,
    github::http::{Get, Got, Method, Reply, Request, Transport},
    hosted::{
        Run, Step,
        programs::{Cmd, Programs},
    },
};
use serde_json::{Value, json};

#[path = "support/formula.rs"]
mod formula;
#[path = "support/key.rs"]
mod key;
#[path = "support/reply.rs"]
mod reply;
use reply::answer;

const V: &str = "2026.11.1";
const TAG: &str = "refs/tags/2026.11.1";
const BRANCH: &str = "refs/heads/2026.11.1";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "89abcdef0123456789abcdef0123456789abcdef";
const API: &str = "https://api.example";
const WEB: &str = "https://pages.example";
const SLUG: &str = "some/hgl-ai";
const TAP: &str = "homebrew-hgraph";
/// Another workflow of the repository.
const OTHER_FILE: &str = "other.yml";
const BOTTLE: &str = "hgl-ai-2026.11.1.arm64_tahoe.bottle.tar.gz";
const FORMULA: &str = "Formula/hgl-ai.rb";
const TOKEN: &str = "ghs_0123456789abcdefghij";
const DARWIN: &str = "aarch64-apple-darwin";
const ARM: &str = "aarch64-unknown-linux-musl";
const INTEL: &str = "x86_64-unknown-linux-musl";
const HEAD: &str = "3333333333333333333333333333333333333333";
const FIRST: &str = "4444444444444444444444444444444444444444";
const MERGED: &str = "5555555555555555555555555555555555555555";

fn archive(target: &str) -> String {
    format!("hgl-ai-{V}-{target}.tar.gz")
}

/// Every file of the release, an archive before what belongs to it.
fn files() -> Vec<String> {
    let of = |on| ["", ".sha256", ".sigstore.json"].map(|end| archive(on) + end);
    [DARWIN, ARM, INTEL].into_iter().flat_map(of).collect()
}

struct Asset {
    id: u64,
    name: String,
    state: &'static str,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct State {
    tag: String,
    /// The release page: whether it is a draft.
    page: Option<bool>,
    assets: Vec<Asset>,
    next: u64,
    runs: Vec<Value>,
    jobs: BTreeMap<u64, Value>,
    kept: BTreeMap<u64, Value>,
    pulls: Vec<Value>,
    /// The formula at each commit of the tap.
    tree: BTreeMap<String, String>,
    branches: BTreeMap<String, String>,
    /// What is given for a token of the App.
    token: String,
    minted: Vec<Value>,
    /// Each request and each write.
    calls: Vec<String>,
    log: Vec<String>,
    /// The tag moves once the files of the page were read this often.
    moves_after: Option<usize>,
    /// The unit whose program is built with these rights, and not with 0755.
    rights: Option<(&'static str, u32)>,
    /// The files of the last archive.
    packed: Vec<String>,
    front_fails: bool,
}

#[derive(Clone)]
struct Hub(Arc<Mutex<State>>, ScriptedClock);

impl State {
    fn put(&mut self, name: &str, bytes: &[u8], state: &'static str) {
        let id = self.next;
        self.next += 1;
        let (name, bytes) = (name.to_owned(), bytes.to_vec());
        self.assets.push(Asset {
            id,
            name,
            state,
            bytes,
        });
    }

    fn shown(&self) -> Vec<Value> {
        let one = |a: &Asset| {
            let digest = format!("sha256:{}", sha256_hex(&a.bytes));
            json!({
                "id": a.id, "name": a.name, "state": a.state, "size": a.bytes.len(),
                "digest": (a.state == "uploaded").then_some(digest),
                "browser_download_url": format!("{WEB}/{SLUG}/releases/download/{V}/{}", a.name),
            })
        };
        self.assets.iter().map(one).collect()
    }

    fn page(&self) -> Option<Value> {
        self.page.map(|draft| {
            json!({
                "id": 1, "tag_name": V, "draft": draft, "assets": self.shown(),
                "html_url": format!("{WEB}/{SLUG}/releases/tag/{V}"),
            })
        })
    }

    fn own(&mut self, method: &Method, path: &[&str], body: &Value) -> Option<(u16, Value)> {
        Some(match (method.as_str(), path) {
            ("GET", ["git", "ref", "tags", V]) => (
                200,
                json!({ "ref": TAG, "object": { "type": "commit", "sha": self.tag } }),
            ),
            ("GET", ["releases", "tags", V]) => match self.page() {
                Some(page) if page["draft"] == false => (200, page),
                _ => (404, json!({})),
            },
            ("GET", ["releases"]) => (200, json!(self.page().into_iter().collect::<Vec<_>>())),
            ("GET", ["releases", "1", "assets"]) => {
                self.moves_after = self.moves_after.and_then(|n| n.checked_sub(1));
                if self.moves_after == Some(0) {
                    self.tag = OTHER.into();
                }
                (200, json!(self.shown()))
            }
            ("POST", ["releases"]) => {
                assert_eq!(body["target_commitish"], COMMIT);
                assert_eq!(body["name"], format!("hgl-ai {V}"));
                self.page = body["draft"].as_bool();
                (201, self.page()?)
            }
            ("PATCH", ["releases", "1"]) => {
                self.page = body["draft"].as_bool();
                (200, self.page()?)
            }
            ("DELETE", ["releases", "assets", id]) => {
                self.assets.retain(|a| a.id.to_string() != *id);
                (204, Value::Null)
            }
            ("GET", ["actions", "runs"]) => (200, json!({ "workflow_runs": self.runs })),
            ("GET", ["actions", "runs", id, "jobs"]) => {
                let jobs = self.jobs.get(&id.parse().unwrap());
                (200, json!({ "jobs": jobs.unwrap_or(&json!([])) }))
            }
            ("GET", ["actions", "runs", id, "artifacts"]) => {
                let kept = self.kept.get(&id.parse().unwrap());
                (200, json!({ "artifacts": kept.unwrap_or(&json!([])) }))
            }
            _ => return None,
        })
    }

    fn tap(
        &mut self,
        method: &Method,
        path: &[&str],
        query: &BTreeMap<String, String>,
        body: &Value,
    ) -> Option<(u16, Value)> {
        let word = |name: &str| body[name].as_str().unwrap().to_owned();
        Some(match (method.as_str(), path) {
            ("GET", ["git", "ref", "heads", name @ ..]) => {
                let name = name.join("/");
                let of = |sha| {
                    let whole = format!("refs/heads/{name}");
                    json!({ "ref": whole, "object": { "type": "commit", "sha": sha } })
                };
                match self.branches.get(&name) {
                    Some(sha) => (200, of(sha)),
                    None => (404, json!({})),
                }
            }
            ("POST", ["git", "refs"]) => {
                let name = word("ref").replace("refs/heads/", "");
                self.branches.insert(name, word("sha"));
                (201, json!({}))
            }
            ("GET", ["contents", "Formula", "hgl-ai.rb"]) => match self.tree.get(&query["ref"]) {
                Some(text) => (
                    200,
                    json!({
                        "encoding": "base64", "content": STANDARD.encode(text), "sha": OTHER,
                    }),
                ),
                None => (404, json!({})),
            },
            ("PUT", ["contents", "Formula", "hgl-ai.rb"]) => {
                let text = STANDARD.decode(word("content")).unwrap();
                let at = "2".repeat(40);
                self.tree
                    .insert(at.clone(), String::from_utf8(text).unwrap());
                self.branches.insert(word("branch"), at);
                (200, json!({}))
            }
            ("GET", ["pulls"]) => {
                assert_eq!(query["head"], format!("some:codex/hgl-ai-{V}"));
                (200, json!(self.pulls))
            }
            ("POST", ["pulls"]) => {
                assert_eq!(body["base"], "main");
                let head = self.branches[&word("head")].clone();
                let pull = pull(7, false, &head);
                self.pulls.push(pull.clone());
                (201, pull)
            }
            ("GET", ["pulls", _, "commits"]) => (200, json!([{ "sha": FIRST }, { "sha": HEAD }])),
            _ => return None,
        })
    }
}

fn pull(number: u64, merged: bool, head: &str) -> Value {
    json!({
        "number": number, "state": if merged { "closed" } else { "open" },
        "merged_at": merged.then_some("2026-12-01T00:00:00Z"), "merge_commit_sha": MERGED,
        "head": { "sha": head, "ref": format!("codex/hgl-ai-{V}") }, "base": { "ref": "main" },
        "html_url": format!("{WEB}/some/{TAP}/pull/{number}"),
    })
}

#[async_trait]
impl Transport for Hub {
    async fn send(&self, request: Request<'_>) -> Result<Reply> {
        let url = url::Url::parse(request.url)?;
        let path: Vec<_> = url.path().trim_start_matches('/').split('/').collect();
        let query = url.query_pairs().into_owned().collect();
        let (method, null) = (&request.method, Value::Null);
        let body = request.body.unwrap_or(&null);
        let who = request.authorization;
        let mut state = self.0.lock().unwrap();
        let call = format!("{method} {}", url.path());
        state.calls.push(call.clone());
        let installation = ["repos", "some", TAP, "installation"];
        // The App's own statement, in three parts.
        if path == installation {
            assert_eq!(who.split('.').count(), 3);
            return Ok(answer(200, json!({ "id": 42 })));
        }
        if path == ["app", "installations", "42", "access_tokens"] {
            assert_eq!(who.split('.').count(), 3);
            state.minted.push(body.clone());
            let mut rights = body["permissions"].clone();
            rights["metadata"] = json!("read");
            let given = json!({
                "token": state.token, "expires_at": self.1.now() + Duration::hours(1),
                "permissions": rights, "repositories": [{ "full_name": format!("some/{TAP}") }],
            });
            return Ok(answer(201, given));
        }
        if *method != Method::GET {
            state.log.push(call.clone());
        }
        // Each repository is asked with its own token.
        let found = match &path[..] {
            ["repos", "some", "hgl-ai", path @ ..] => {
                assert_eq!(who, "Bearer repo-token");
                state.own(method, path, body)
            }
            ["repos", "some", TAP, path @ ..] => {
                assert_eq!(who, format!("Bearer {}", state.token));
                state.tap(method, path, &query, body)
            }
            _ => None,
        };
        let (status, body) = found.unwrap_or_else(|| panic!("unexpected: {call}"));
        Ok(answer(status, body))
    }

    async fn read(&self, get: Get<'_>) -> Result<Got> {
        assert_eq!(get.authorization, Some("Bearer repo-token"));
        let base = format!("{API}/repos/{SLUG}/releases/assets/");
        let id = get.url.strip_prefix(&base).unwrap();
        let state = self.0.lock().unwrap();
        let asset = state.assets.iter().find(|a| a.id.to_string() == id);
        Ok(Got::of(200, &asset.unwrap().bytes, get.keep))
    }
}

/// Each file below a directory, from there.
fn below(dir: &Path, from: &Path, found: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => below(&path, from, found),
            false => found.push(path.strip_prefix(from).unwrap().to_str().unwrap().into()),
        }
    }
}

impl Programs for Hub {
    fn run(&self, cmd: &Cmd) -> Result<String> {
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        let program = cmd.program.rsplit('/').next().unwrap();
        let mut state = self.0.lock().unwrap();
        Ok(match (program, &args[..]) {
            ("gh", ["release", "upload", V, "--repo", SLUG, file]) => {
                state.log.push(format!("upload {file}"));
                state.calls.push(format!("upload {file}"));
                state.put(file, &fs::read(cmd.dir.join(file))?, "uploaded");
                String::new()
            }
            (
                "gh",
                [
                    "attestation",
                    "verify",
                    archive,
                    "--bundle",
                    bundle,
                    rest @ ..,
                ],
            ) => {
                let [
                    "--repo",
                    SLUG,
                    "--cert-identity",
                    signer,
                    "--source-ref",
                    from,
                    "--cert-oidc-issuer",
                    "https://token.actions.githubusercontent.com",
                    "--format",
                    "json",
                ] = rest
                else {
                    panic!("{rest:?}")
                };
                state.calls.push("attestation".into());
                // The bundle binds the checksum, the whole ref and the workflow.
                let text = fs::read_to_string(cmd.dir.join(bundle))?;
                let words: Vec<_> = text.split_whitespace().collect();
                let sum = sha256_hex(&fs::read(cmd.dir.join(archive))?);
                let by = format!("{WEB}/{SLUG}/.github/workflows/{}@{from}", words[2]);
                let is_it = words[0] == sum && words[1] == *from && by == **signer;
                ensure!(is_it, "no such attestation");
                json!([{ "verificationResult": {
                    "signature": { "certificate": {
                        "subjectAlternativeName": signer, "sourceRepositoryRef": from,
                    } },
                    "statement": { "subject": [{ "digest": { "sha256": sum } }] },
                } }])
                .to_string()
            }
            (
                "cargo",
                [
                    "build",
                    "--release",
                    "--locked",
                    "--bins",
                    "--target",
                    DARWIN,
                    ..,
                ],
            ) => {
                let unit = args[7].split('/').nth(1).unwrap();
                let program = cmd.dir.join(format!("built-{unit}"));
                fs::write(&program, unit)?;
                let may = state.rights.filter(|(of, _)| unit == *of);
                let may = may.map_or(0o755, |(_, may)| may);
                fs::set_permissions(&program, fs::Permissions::from_mode(may))?;
                let program = json!({ "reason": "compiler-artifact", "executable": program });
                format!("{program}\n{}\n", json!({ "reason": "build-finished" }))
            }
            ("codesign", _) => String::new(),
            ("lipo", ["-archs", _]) => "arm64\n".into(),
            ("tar", ["-czf", to, name]) => {
                let quiet = ("COPYFILE_DISABLE".to_owned(), Some("1".to_owned()));
                assert!(cmd.env.contains(&quiet));
                let tree = cmd.dir.join(name);
                state.packed.clear();
                below(&tree, &tree, &mut state.packed);
                state.packed.sort();
                fs::write(cmd.dir.join(to), state.packed.join("\n"))?;
                String::new()
            }
            ("tar", ["-xzf", _, "-C", _]) => String::new(),
            ("hgl-ai", ask) => {
                assert!(cmd.env.contains(&("HGL_AI_ROOT".to_owned(), None)));
                match ask {
                    ["--version"] if state.front_fails => bail!("status 3"),
                    ["--version"] => format!("hgl-ai {V} ({})\n", &COMMIT[..12]),
                    ["help", "--json"] => {
                        json!({ "groups": ["checks", "install", "tree", "bridge"] }).to_string()
                    }
                    ["help", "install"] => String::new(),
                    _ => panic!("{ask:?}"),
                }
            }
            _ => panic!("unexpected: {program} {args:?}"),
        })
    }
}

struct World {
    hub: Hub,
    dir: OwnedDir,
    env: BTreeMap<String, String>,
}

impl World {
    fn new() -> Self {
        let dir = OwnedDir::new("release-hosted").unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        for dir in ["packaging", ".github/workflows"] {
            fs::create_dir_all(at(dir)).unwrap();
        }
        fs::write(at("packaging/hgl-ai.rb.tmpl"), formula::template()).unwrap();
        for (file, name) in [("release.yml", "Release"), (OTHER_FILE, "Other")] {
            let text = format!("name: {name}\n\non:\n  push:\n    name: Release\n");
            fs::write(at(".github/workflows/") + file, text).unwrap();
        }
        let state = State {
            tag: COMMIT.into(),
            next: 100,
            branches: [("main".to_owned(), "1".repeat(40))].into(),
            token: TOKEN.into(),
            ..State::default()
        };
        let clock = ScriptedClock::at_epoch();
        let pem = fs::read_to_string(key::File::new(0o600).path()).unwrap();
        let (temp, output) = (at(""), at("output"));
        let env = [
            ("RUNNER_TEMP", &*temp),
            ("GITHUB_OUTPUT", &output),
            ("GITHUB_API_URL", API),
            ("GITHUB_SERVER_URL", WEB),
            ("GITHUB_REPOSITORY", SLUG),
            ("GITHUB_REF", TAG),
            ("GITHUB_EVENT_NAME", "push"),
            ("GITHUB_RUN_ID", "500"),
            ("GITHUB_RUN_ATTEMPT", "1"),
            ("GH_TOKEN", "repo-token"),
            ("VERSION", V),
            ("RELEASE_COMMIT", COMMIT),
            ("TAP_APP_ID", "1234"),
            ("TAP_APP_PRIVATE_KEY", &pem),
        ];
        let env = env.map(|(name, value)| (name.to_owned(), value.to_owned()));
        let world = Self {
            hub: Hub(Arc::new(Mutex::new(state)), clock),
            env: env.into(),
            dir,
        };
        fs::create_dir(world.at("dist")).unwrap();
        for on in [DARWIN, ARM, INTEL] {
            let (name, text) = (archive(on), format!("{on} archive\n"));
            let side = format!("{}  {name}\n", sha256_hex(text.as_bytes()));
            world.write(&name, &text);
            world.write(&format!("{name}.sha256"), &side);
        }
        world.sign(TAG, "release.yml");
        world
    }

    /// With every file verified.
    async fn verified() -> Self {
        let mut world = Self::new();
        world.good(&Step::Verify).await;
        let told = world.told();
        let manifest = told.strip_prefix("manifest<<EOF\n").unwrap();
        let manifest = manifest.strip_suffix("EOF\n").unwrap();
        world.set("VERIFIED_MANIFEST", manifest);
        world.clear();
        world
    }

    fn at(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    /// A file that was built.
    fn write(&self, name: &str, text: &str) {
        fs::write(self.at("dist").join(name), text).unwrap();
    }

    fn read(&self, name: &str) -> Vec<u8> {
        fs::read(self.at("dist").join(name)).unwrap()
    }

    /// The bundle of each archive, for this ref and by this workflow.
    fn sign(&self, from: &str, by: &str) {
        for on in [DARWIN, ARM, INTEL] {
            let name = archive(on);
            let sum = sha256_hex(&self.read(&name));
            self.write(
                &format!("{name}.sigstore.json"),
                &format!("{sum} {from} {by}\n"),
            );
        }
    }

    fn set(&mut self, name: &str, value: &str) {
        self.env.insert(name.into(), value.into());
    }

    fn state<T>(&self, with: impl FnOnce(&mut State) -> T) -> T {
        with(&mut self.hub.0.lock().unwrap())
    }

    /// Forget what was told and done, but not what is there.
    fn clear(&self) {
        drop(fs::remove_file(self.at("output")));
        self.state(|s| (s.log.clear(), s.calls.clear()));
    }

    fn told(&self) -> String {
        fs::read_to_string(self.at("output")).unwrap_or_default()
    }

    fn log(&self) -> Vec<String> {
        self.state(|s| std::mem::take(&mut s.log))
    }

    fn calls(&self) -> usize {
        self.state(|s| s.calls.len())
    }

    /// The release page: whether it is a draft, and its files with their bytes.
    fn page(&self, draft: bool, files: &[(&str, &[u8], &'static str)]) {
        self.state(|s| {
            (s.page, s.next) = (Some(draft), 100);
            s.assets.clear();
            for (name, bytes, state) in files {
                s.put(name, bytes, state);
            }
        });
    }

    /// A page with every file, where the last one is there, `missing`, `empty` or a `starter`.
    fn whole(&self, draft: bool, last: &str) {
        self.page(draft, &[]);
        let files = files();
        let (own, others) = files.split_last().unwrap();
        self.state(|s| {
            for name in others {
                s.put(name, &self.read(name), "uploaded");
            }
            match last {
                "present" => s.put(own, &self.read(own), "uploaded"),
                "empty" => s.put(own, b"", "uploaded"),
                "starter" => s.put(own, b"", "starter"),
                _ => {}
            }
        });
    }

    fn built(&self, id: u64) {
        self.run(id, "success", false, V, "");
    }

    /// An earlier run. `from`: what GitHub puts behind the workflow's path.
    fn run(&self, id: u64, ends: &str, expired: bool, on: &str, from: &str) {
        let run = json!({
            "id": id, "path": format!(".github/workflows/release.yml{from}"), "event": "push",
            "head_branch": on, "head_sha": COMMIT, "status": "completed", "conclusion": ends,
            "html_url": WEB,
        });
        let job = |on: &str, ends: &str| json!({ "name": format!("build {on}"), "run_attempt": 1, "conclusion": ends });
        let jobs = json!([
            job(INTEL, ends),
            job(ARM, "success"),
            job(DARWIN, "success")
        ]);
        let kept = [INTEL, ARM, DARWIN].map(|on| format!("hgl-ai-{on}"));
        let kept = kept.map(|name| json!({ "name": name, "expired": expired }));
        self.state(|s| {
            s.runs.push(run);
            s.jobs.insert(id, jobs);
            s.kept.insert(id, json!(kept));
        });
    }

    async fn step(&self, step: &Step) -> Result<Done> {
        let env = self.env.iter().map(|(a, b)| (a.into(), b.into()));
        let run = Run {
            env: env.collect(),
            root: self.dir.path().to_owned(),
            list: Arc::new(List::own().unwrap()),
            http: Arc::new(self.hub.clone()),
            programs: Box::new(self.hub.clone()),
            clock: Arc::new(self.hub.1.clone()),
        };
        run.step(step).await
    }

    async fn good(&self, step: &Step) -> String {
        self.step(step).await.unwrap().text
    }

    /// The error, which the workflow shows as its own.
    async fn bad(&self, step: &Step) -> String {
        let why = self.step(step).await.expect_err("an error");
        let text = why.downcast::<WithValue>().unwrap().text;
        let text = text.strip_prefix("::error::").unwrap();
        assert!(!text.contains('\n'), "{text}");
        text.to_owned()
    }

    /// The plan that the workflow is told.
    async fn plan(&self) -> (bool, bool, String) {
        self.clear();
        self.good(&Step::Plan).await;
        assert!(self.log().is_empty());
        let told = self.told();
        let of = |key: &str| {
            let mut lines = told.lines().filter_map(|l| l.split_once('='));
            lines.find(|(k, _)| *k == key).unwrap().1.to_owned()
        };
        (
            of("published") == "true",
            of("build") == "true",
            of("build_run"),
        )
    }

    fn uploads(&self, files: &[String]) -> Vec<String> {
        let mut files = files.to_vec();
        files.sort();
        files.iter().map(|file| format!("upload {file}")).collect()
    }
}

fn reuse(run: u64) -> (bool, bool, String) {
    (false, false, run.to_string())
}

fn build() -> (bool, bool, String) {
    (false, true, String::new())
}

const LET_OUT: &str = "PATCH /repos/some/hgl-ai/releases/1";
const CREATE: &str = "POST /repos/some/hgl-ai/releases";

#[tokio::test]
async fn a_build_verifies_for_its_own_whole_ref_alone() {
    let mut w = World::new();
    w.set("GITHUB_REF", BRANCH);
    w.sign(BRANCH, "release.yml");
    w.good(&Step::Verify).await;
    assert_eq!(w.calls(), 3);
    w.clear();
    // The branch has the name of the tag.
    w.set("GITHUB_REF", TAG);
    w.set("BUILD_RUN", "401");
    let why = w.bad(&Step::Verify).await;
    assert!(why.contains("earlier run 401") && why.contains("delete that run's artifacts"));
    assert!(w.told().is_empty());
}

#[tokio::test]
async fn a_build_of_another_workflow_at_the_ref_is_refused() {
    let mut w = World::new();
    w.sign(TAG, OTHER_FILE);
    // Also where that workflow is the one that asks.
    let own = format!("{SLUG}/.github/workflows/{OTHER_FILE}@{TAG}");
    w.set("GITHUB_WORKFLOW_REF", &own);
    let why = w.bad(&Step::Verify).await;
    assert!(
        why.contains("does not hold") && w.told().is_empty(),
        "{why}"
    );
    w.sign(TAG, "release.yml");
    let named = |file: &str, text: &str| {
        fs::write(w.at(".github/workflows").join(file), text).unwrap();
    };
    named("release.yml", "name: Release # publishes tags\n");
    w.good(&Step::Verify).await;
    w.clear();
    // Which one of two with the name publishes is not known.
    for text in ["name: Release\n", "\"name\": 'Release'\n"] {
        named(OTHER_FILE, text);
        let why = w.bad(&Step::Verify).await;
        assert!(why.contains("2 files") && w.told().is_empty(), "{why}");
    }
    named(OTHER_FILE, "name: [\n");
    let why = w.bad(&Step::Verify).await;
    assert!(why.contains("other.yml is no YAML"), "{why}");
}

#[tokio::test]
async fn each_archive_has_its_own_checksum_and_bundle() {
    let files = files();
    let w = World::new();
    w.good(&Step::Verify).await;
    let told = w.told();
    for name in &files {
        let line = format!("{}  {name}\n", sha256_hex(&w.read(name)));
        assert!(told.contains(&line), "{told}");
    }
    w.clear();
    for (from, to) in [(1, 4), (2, 5)] {
        let held = w.read(&files[to]);
        fs::write(w.at("dist").join(&files[to]), w.read(&files[from])).unwrap();
        let why = w.bad(&Step::Verify).await;
        assert!(why.contains(&files[3]), "{why}");
        fs::write(w.at("dist").join(&files[to]), held).unwrap();
    }
    w.write(&files[8], "");
    assert!(w.bad(&Step::Verify).await.contains(&files[8]));
    fs::remove_file(w.at("dist").join(&files[8])).unwrap();
    assert!(w.bad(&Step::Verify).await.contains(&files[8]));
    assert!(w.told().is_empty());
}

/// The digest is right each time. The step for the formula refuses the same files.
#[tokio::test]
async fn verify_wants_a_checksum_file_to_name_its_own_archive() {
    let w = World::new();
    let side = format!("{}.sha256", archive(ARM));
    let held = String::from_utf8(w.read(&side)).unwrap();
    let more = format!("{} {}\n", held.trim_end(), archive(INTEL));
    let unnamed = held.split(' ').next().unwrap();
    // A name that begins with a space, a name on a line of its own, and a second record.
    let spaced = held.replace("  ", "   ");
    let apart = held.replace("  ", "\n");
    let twice = held.repeat(2);
    for bad in [
        &held.replace(ARM, INTEL),
        &more,
        unnamed,
        &format!("{unnamed} \t\n"),
        &spaced,
        &apart,
        &twice,
    ] {
        w.write(&side, bad);
        let why = w.bad(&Step::Verify).await;
        assert!(why.contains(&archive(ARM)) && w.told().is_empty(), "{why}");
    }
    w.write(&side, &held.replace("  ", " *"));
    w.good(&Step::Verify).await;
}

#[tokio::test]
async fn a_release_whose_checksum_file_names_another_archive_is_not_all_out() {
    let w = World::new();
    w.whole(false, "present");
    assert_eq!(w.plan().await, (true, false, String::new()));
    let side = format!("{}.sha256", archive(ARM));
    let held = String::from_utf8(w.read(&side)).unwrap();
    w.write(&side, &held.replace(ARM, INTEL));
    w.whole(false, "present");
    let why = w.bad(&Step::Plan).await;
    assert!(why.contains("the owner decides"), "{why}");
}

#[tokio::test]
async fn files_that_were_not_verified_reach_no_release() {
    let w = World::verified().await;
    let last = files().pop().unwrap();
    for text in ["another build", ""] {
        w.write(&last, text);
        w.bad(&Step::Publish).await;
    }
    fs::remove_file(w.at("dist").join(&last)).unwrap();
    assert!(w.bad(&Step::Publish).await.contains(&last));
    assert_eq!(w.calls(), 0);
}

#[tokio::test]
async fn a_release_is_made_or_finished_and_published_once() {
    let w = World::verified().await;
    let files = files();
    let out = [LET_OUT.to_owned()];
    w.good(&Step::Publish).await;
    let new = [vec![CREATE.to_owned()], w.uploads(&files), out.to_vec()];
    assert_eq!(w.log(), new.concat());
    // Again.
    assert!(w.good(&Step::Publish).await.contains("nothing to change"));
    assert!(w.log().is_empty());

    // Only the last bundle is missing.
    w.whole(true, "missing");
    w.good(&Step::Publish).await;
    assert_eq!(w.log(), [w.uploads(&files[8..]), out.to_vec()].concat());
    w.state(|s| assert_eq!(s.assets[8].bytes, w.read(&files[8])));

    // The first archive, and an upload that broke off.
    let first = w.read(&files[0]);
    w.page(
        true,
        &[(&files[0], &first, "uploaded"), (&files[1], b"", "starter")],
    );
    w.good(&Step::Publish).await;
    let deleted = "DELETE /repos/some/hgl-ai/releases/assets/101".to_owned();
    let rest = [vec![deleted], w.uploads(&files[1..]), out.to_vec()];
    assert_eq!(w.log(), rest.concat());
}

#[tokio::test]
async fn a_release_with_another_file_is_left_as_it_is() {
    let w = World::verified().await;
    let files = files();
    let refused = async |name: &str| {
        let why = w.bad(&Step::Publish).await;
        assert!(why.contains(name), "{why}");
        assert!(w.log().is_empty());
    };
    w.whole(true, "empty");
    refused(&files[8]).await;
    for at in [0, 1] {
        w.page(true, &[(&files[at], b"other", "uploaded")]);
        refused(&files[at]).await;
    }
    w.page(
        true,
        &[
            (&files[0], b"", "starter"),
            (&files[1], b"other", "uploaded"),
        ],
    );
    refused(&files[1]).await;
    w.page(false, &[("other.tar.gz", b"other", "uploaded")]);
    refused("other.tar.gz").await;
    w.whole(false, "missing");
    refused(&files[8]).await;
    w.page(false, &[]);
    refused(&format!("gh release delete {V} --yes --repo {SLUG}")).await;
    w.state(|s| (s.page, s.tag) = (None, OTHER.into()));
    refused("not at the verified commit").await;
}

#[tokio::test]
async fn a_tag_that_moves_while_the_files_are_read_publishes_nothing() {
    let w = World::verified().await;
    for (draft, after) in [(false, 1), (true, 1), (true, 2)] {
        w.whole(draft, "present");
        w.state(|s| (s.tag, s.moves_after) = (COMMIT.into(), Some(after)));
        let why = w.bad(&Step::Publish).await;
        assert!(why.contains("not at the verified commit"), "{why}");
        assert!(w.log().is_empty(), "{draft} {after}");
    }
}

#[tokio::test]
async fn a_whole_release_is_not_built_again() {
    let w = World::new();
    w.whole(false, "present");
    assert_eq!(w.plan().await, (true, false, String::new()));
    for last in ["missing", "empty", "starter"] {
        w.state(|s| s.runs.clear());
        w.whole(false, last);
        w.built(401);
        assert_eq!(w.plan().await, reuse(401), "{last}");
    }
    w.state(|s| s.runs.clear());
    for (last, count) in [("present", 9), ("missing", 8), ("empty", 9)] {
        w.whole(false, last);
        w.state(|s| s.assets[1].bytes = b"other".to_vec());
        w.clear();
        let why = w.bad(&Step::Plan).await;
        assert!(why.contains(&format!("has {count} files")), "{why}");
        assert!(w.told().is_empty() && w.log().is_empty());
    }
}

#[tokio::test]
async fn the_earliest_whole_build_of_the_tag_is_taken() {
    let w = World::new();
    let files = files();
    let first = w.read(&files[0]);
    w.page(true, &[(&files[0], &first, "uploaded")]);
    w.run(398, "success", true, V, "");
    w.clear();
    let why = w.bad(&Step::Plan).await;
    assert!(why.contains("has 1 files") && w.told().is_empty(), "{why}");
    w.run(399, "failure", false, V, "");
    w.run(397, "success", false, "2026.11.1-other", "");
    // GitHub says itself that it is of the branch.
    w.run(396, "success", false, V, &format!("@{BRANCH}"));
    w.run(402, "success", false, V, &format!("@{TAG}"));
    w.built(401);
    assert_eq!(w.plan().await, reuse(401));
}

#[tokio::test]
async fn a_tag_without_a_build_is_built_and_a_branch_asks_nothing() {
    let mut w = World::new();
    assert_eq!(w.plan().await, build());
    w.page(true, &[]);
    assert_eq!(w.plan().await, build());
    // Run again whole: what its first attempt built.
    w.set("GITHUB_RUN_ID", "501");
    w.set("GITHUB_RUN_ATTEMPT", "2");
    assert_eq!(w.plan().await, build());
    w.built(501);
    assert_eq!(w.plan().await, reuse(501));
    w.set("GITHUB_RUN_ATTEMPT", "1");
    assert_eq!(w.plan().await, build());
    w.set("GITHUB_REF", "refs/heads/main");
    w.set("GITHUB_EVENT_NAME", "workflow_dispatch");
    assert_eq!(w.plan().await, build());
    assert_eq!(w.calls(), 0);
}

#[tokio::test]
async fn a_start_by_hand_on_a_tag_is_for_its_commit_alone() {
    let mut w = World::new();
    w.set("GITHUB_EVENT_NAME", "workflow_dispatch");
    let padded = &format!("{COMMIT}\n");
    for (id, commit, why) in [
        ("intent-1", OTHER, "not at the intent's commit"),
        ("intent-1", "", "needs the whole commit"),
        ("intent-1", "0123456", "needs the whole commit"),
        ("", COMMIT, "needs the id of its intent"),
        (" intent-1", COMMIT, "needs the id of its intent"),
        ("intent-1", padded, "needs the whole commit"),
    ] {
        w.set("INTENT_ID", id);
        w.set("INTENT_COMMIT", commit);
        let error = w.bad(&Step::Plan).await;
        assert!(error.contains(why), "{error}");
        assert!(w.calls() == 0 && w.told().is_empty());
    }
    w.set("INTENT_ID", "intent-1");
    w.set("INTENT_COMMIT", COMMIT);
    assert_eq!(w.plan().await, build());
    // The next one, which was queued, takes what the first has built.
    w.built(500);
    w.set("GITHUB_RUN_ID", "501");
    assert_eq!(w.plan().await, reuse(500));
}

fn formula_step() -> Step {
    Step::Formula {
        out: "Formula/hgl-ai.rb".into(),
    }
}

/// The formula that the workflow renders.
async fn rendered(w: &World) -> String {
    w.good(&formula_step()).await;
    fs::read_to_string(w.at(FORMULA)).unwrap()
}

#[tokio::test]
async fn the_formula_has_each_archive_with_the_checksum_that_names_it() {
    let mut w = World::new();
    let text = rendered(&w).await;
    assert!(!text.contains("{{"), "{text}");
    for on in [DARWIN, ARM, INTEL] {
        let name = archive(on);
        let url = format!("url \"{WEB}/{SLUG}/releases/download/{V}/{name}\"");
        let sum = format!("sha256 \"{}\"", sha256_hex(&w.read(&name)));
        assert!(text.contains(&url) && text.contains(&sum), "{text}");
    }
    let side = format!("{}.sha256", archive(ARM));
    let held = String::from_utf8(w.read(&side)).unwrap();
    w.write(&side, &held.replace("  ", " *"));
    assert_eq!(rendered(&w).await, text);
    let more = format!("{} {}\n", held.trim_end(), archive(INTEL));
    let unnamed = held.split(' ').next().unwrap();
    for bad in [&held.replace(ARM, INTEL), &more, unnamed] {
        w.write(&side, bad);
        let why = w.bad(&formula_step()).await;
        assert!(why.contains(&format!("{side} is not of")), "{why}");
    }
    w.write(&side, &held);
    for version in [
        "latest",
        "v2026.11.1",
        "2026.13.1",
        "2026.11.0",
        "2026.11.01",
    ] {
        w.set("VERSION", version);
        let why = w.bad(&formula_step()).await;
        assert!(why.contains("no version"), "{why}");
    }
}

/// The formula as the bottle's run leaves it.
fn bottled(plain: &str, web: &str, bottle: &[u8], more: &str) -> String {
    let stanza = format!(
        "  license \"MIT\"\n\n  bottle do\n{more}    root_url \"{web}/{SLUG}/releases/download/{V}\"\n    \
         sha256 cellar: :any_skip_relocation, arm64_tahoe: \"{}\"\n  end\n\n",
        sha256_hex(bottle)
    );
    plain.replace("  license \"MIT\"\n\n", &stanza)
}

/// The published release with its bottle, and the formula that belongs to it.
async fn released() -> (World, String) {
    let w = World::new();
    w.whole(false, "present");
    w.state(|s| s.put(BOTTLE, b"bottle", "uploaded"));
    let text = rendered(&w).await;
    (w, text)
}

/// One pull request, with the formula at its head, its first commit and its merge.
fn pulled(w: &World, merged: bool, head: &str, first: &str, merge: &str) {
    w.state(|s| {
        s.pulls = vec![pull(8, merged, HEAD)];
        for (at, text) in [(HEAD, head), (FIRST, first), (MERGED, merge)] {
            s.tree.insert(at.into(), text.into());
        }
    });
}

#[tokio::test]
async fn the_pull_request_of_the_tap_is_opened_once() {
    let (w, plain) = released().await;
    w.state(|s| s.tree.insert("1".repeat(40), "the last release".into()));
    assert!(w.good(&Step::Tap).await.ends_with("/pull/7"));
    let to = format!("/repos/some/{TAP}");
    let made = [
        format!("POST {to}/git/refs"),
        format!("PUT {to}/contents/{FORMULA}"),
        format!("POST {to}/pulls"),
    ];
    assert_eq!(w.log(), made);
    w.state(|s| assert_eq!(s.tree[&"2".repeat(40)], plain));
    // Broken off before the pull request: only that is missing.
    w.state(|s| s.pulls.clear());
    w.good(&Step::Tap).await;
    assert_eq!(w.log(), made[2..]);
    assert!(w.good(&Step::Tap).await.contains("no other one is opened"));
    assert!(w.log().is_empty());
    w.state(|s| {
        let wanted = json!({
            "repositories": [TAP],
            "permissions": { "contents": "write", "pull_requests": "write" },
        });
        assert!(s.minted.iter().all(|minted| *minted == wanted));
    });
    // The key goes with the step.
    let left = fs::read_dir(w.dir.path()).unwrap();
    let left = left.map(|e| e.unwrap().file_name().into_string().unwrap());
    assert!(!left.into_iter().any(|name| name.contains("key")));
}

#[tokio::test]
async fn the_pull_request_that_is_there_has_the_formula_or_it_with_a_published_bottle() {
    let (w, plain) = released().await;
    let stanza = bottled(&plain, WEB, b"bottle", "");
    for (text, kind) in [(&plain, "(exact)"), (&stanza, "(stanza)")] {
        for merged in [false, true] {
            pulled(&w, merged, text, &plain, text);
            let said = w.good(&Step::Tap).await;
            assert!(said.contains(kind), "{said}");
            assert_eq!(said.contains(MERGED), merged);
        }
    }
    let edited = format!("{plain}  # edited\n");
    let comment = stanza.replace("    sha256 cellar", "    # sha256 cellar");
    for bad in [
        &bottled(&plain, WEB, b"other", ""),
        &bottled(&plain, "https://other.example", b"bottle", ""),
        &bottled(&plain, WEB, b"bottle", "    extra_call\n"),
        &comment,
        &edited,
    ] {
        pulled(&w, false, bad, &plain, "");
        let why = w.bad(&Step::Tap).await;
        assert!(why.contains(HEAD) && why.contains("neither"), "{why}");
    }
    // A bottle that is published and that the list does not name.
    let other = |text: &str| text.replace("arm64_tahoe", "x86_64_linux");
    w.state(|s| s.put(&other(BOTTLE), b"bottle", "uploaded"));
    pulled(&w, false, &other(&stanza), &plain, "");
    let why = w.bad(&Step::Tap).await;
    assert!(why.contains(HEAD) && why.contains("neither"), "{why}");
    pulled(&w, true, &plain, &plain, &edited);
    let why = w.bad(&Step::Tap).await;
    assert!(why.contains(MERGED) && why.contains("neither"), "{why}");
    pulled(&w, false, &stanza, "changed", "");
    let why = w.bad(&Step::Tap).await;
    assert!(why.contains(&format!("{FIRST} was changed")), "{why}");
    pulled(&w, false, &plain, &plain, "");
    w.state(|s| s.pulls.push(pull(9, true, HEAD)));
    let why = w.bad(&Step::Tap).await;
    assert!(why.contains("2 pull requests"), "{why}");
    assert!(w.log().is_empty());
}

#[tokio::test]
async fn the_tap_waits_for_the_release_and_needs_its_app() {
    let (mut w, _) = released().await;
    w.whole(true, "present");
    let why = w.bad(&Step::Tap).await;
    assert!(why.contains("is not published"), "{why}");
    w.whole(false, "present");
    let long = format!("ghs_stateless.{}9", "ab.".repeat(90));
    w.state(|s| s.token = long);
    w.good(&Step::Tap).await;
    for token in ["ghs_0123456789 abcdef", "ghs_0123456789\nabcdefghij", ""] {
        w.state(|s| s.token = token.into());
        let why = w.bad(&Step::Tap).await;
        assert!(why.contains("has not the form of one"), "{why}");
        assert!(token.is_empty() || !why.contains(token));
    }
    let moved = w.state(|s| std::mem::replace(&mut s.tag, OTHER.into()));
    assert!(
        w.bad(&Step::Tap)
            .await
            .contains("not at the released commit")
    );
    w.state(|s| s.tag = moved);
    w.set("TAP_APP_ID", "");
    assert!(w.bad(&Step::Tap).await.contains("TAP_APP_ID"));
    w.set("TAP_APP_ID", "1234");
    w.set("TAP_APP_PRIVATE_KEY", "");
    assert!(w.bad(&Step::Tap).await.contains("TAP_APP_PRIVATE_KEY"));
}

impl World {
    /// A checkout of small units.
    fn units(&self, more: &[(&str, &str)]) {
        drop(fs::remove_dir_all(self.at("units")));
        let front = "platforms = [\"linux-x86_64\", \"macos-arm64\"]";
        for (unit, text) in [("cli", front)].iter().chain(more) {
            let dir = self.at("units").join(unit);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("unit.toml"),
                format!("name = \"{unit}\"\n{text}\n"),
            )
            .unwrap();
        }
        let manifest = format!("[package]\nname = \"hgl-ai-cli\"\nversion = \"{V}\"\n");
        fs::write(self.at("units/cli/Cargo.toml"), manifest).unwrap();
        fs::create_dir_all(self.at("contracts/demo")).unwrap();
        for file in [
            "contracts/demo/a.json",
            "LICENSE",
            "README.md",
            "units/README.md",
        ] {
            fs::write(self.at(file), "").unwrap();
        }
    }

    fn packages() -> Self {
        let mut w = Self::new();
        w.set("HGL_AI_BUILD_COMMIT", COMMIT);
        w.set("DIST_DIR", "packages");
        w
    }

    /// No archive, and nothing of the work on it.
    fn left_nothing(&self) -> bool {
        fs::read_dir(self.at("packages")).is_ok_and(|mut left| left.next().is_none())
    }
}

fn package(target: &str) -> Step {
    Step::Package {
        target: target.into(),
    }
}

#[tokio::test]
async fn a_unit_is_packed_for_the_platforms_of_its_list_alone() {
    let w = World::packages();
    w.units(&[
        (
            "tree",
            "# \"platforms\" of a worker\nplatforms = [ # where it runs\n  \"linux-x86_64\",\n  \
             \"macos-arm64\", # the Macs\n]",
        ),
        (
            "hub",
            "platforms = [\"linux-x86_64\", \"linux-arm64\"] # not \"macos-arm64\"\n\
             # Workers on \"macos-arm64\" reach it.\nprovides = [\"a\"]",
        ),
        (
            "late",
            "platforms = [\n  \"linux-x86_64\",\n  # \"macos-arm64\",\n]\n[service]\n\
             platforms = [\"macos-arm64\"]",
        ),
    ]);
    w.good(&package(DARWIN)).await;
    let packed = w.state(|s| s.packed.clone());
    let want = [
        "LICENSE",
        "README.md",
        "bin/hgl-ai",
        "contracts/demo/a.json",
        "units/cli/unit.toml",
        "units/tree/bin/hgl-ai-tree",
        "units/tree/unit.toml",
    ];
    assert_eq!(packed, want);
    let name = archive(DARWIN);
    let read = |name: &str| fs::read(w.at("packages").join(name)).unwrap();
    let side = format!("{}  {name}\n", sha256_hex(&read(&name)));
    assert_eq!(read(&format!("{name}.sha256")), side.as_bytes());
    assert_eq!(fs::read_dir(w.at("packages")).unwrap().count(), 2);
}

#[tokio::test]
async fn a_package_that_is_not_whole_leaves_no_archive() {
    let mut w = World::packages();
    for bad in [
        "job = \"none\"",
        "platforms = [\"macos-arm64\"",
        "platforms = \"macos-arm64\"",
        "platforms = []",
        "[service]\nplatforms = [\"macos-arm64\"]",
    ] {
        w.units(&[("tree", bad)]);
        let why = w.bad(&package(DARWIN)).await;
        assert!(
            why.contains("the platforms of units/tree/unit.toml"),
            "{why}"
        );
        assert!(w.left_nothing());
    }
    w.units(&[("tree", "")]);
    let link = w.at("units/tree/unit.toml");
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("gone", &link).unwrap();
    let why = w.bad(&package(DARWIN)).await;
    assert!(
        why.contains("the platforms of units/tree/unit.toml"),
        "{why}"
    );
    // What cannot be looked at could be a unit.
    w.units(&[]);
    std::os::unix::fs::symlink("ring", w.at("units/ring")).unwrap();
    let why = w.bad(&package(DARWIN)).await;
    assert!(why.contains("the units cannot be read"), "{why}");
    w.units(&[("tree", "platforms = [\"macos-arm64\"]")]);
    // The owner runs it, whatever the others may do.
    for may in [0o644, 0o645, 0o654] {
        w.state(|s| s.rights = Some(("tree", may)));
        let why = w.bad(&package(DARWIN)).await;
        assert!(
            why.contains("is not executable") && w.left_nothing(),
            "{why}"
        );
    }
    w.state(|s| s.rights = Some(("tree", 0o744)));
    w.good(&package(DARWIN)).await;
    fs::remove_dir_all(w.at("packages")).unwrap();
    w.units(&[]);
    w.state(|s| s.front_fails = true);
    let why = w.bad(&package(DARWIN)).await;
    assert!(why.contains("--version") && w.left_nothing(), "{why}");
    w.state(|s| s.front_fails = false);
    // A musl target needs its C compiler, and the version is the front's.
    let why = w.bad(&package(ARM)).await;
    assert!(
        why.contains("CC_aarch64_unknown_linux_musl=musl-gcc"),
        "{why}"
    );
    for target in ["x86_64-pc-windows-msvc", "x86_64-apple-darwin"] {
        w.bad(&package(target)).await;
    }
    w.set("VERSION", "2026.11.2");
    assert!(w.bad(&package(DARWIN)).await.contains("not 2026.11.2"));
}

#[test]
fn a_step_takes_its_own_words_alone() {
    assert_eq!(Step::parse(&["tap"]), Some(Step::Tap));
    assert_eq!(Step::parse(&["package", ARM]), Some(package(ARM)));
    for words in [
        &[][..],
        &["plan", "more"],
        &["formula"],
        &["formula", "file"],
        &["package"],
        &["package", "--help"],
        &["other"],
    ] {
        assert_eq!(Step::parse(words), None, "{words:?}");
    }
}
