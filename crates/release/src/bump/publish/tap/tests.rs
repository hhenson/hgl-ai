//! Scripted GitHub and a remote ref shared by racing commands. No real clock or transport.
use std::sync::Mutex;

use super::*;
use crate::exec::{BranchUpdate, BranchUpdated, Output};
use crate::release_back::{
    store::{MemoryReleaseStore, ReleaseStore},
    version::{Dispatch, VersionRecord, VersionTapJournal},
};
use crate::testutil::settings;

const BASE: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";
const OWNER: &str = "3333333333333333333333333333333333333333";
const UPDATED: &str = "4444444444444444444444444444444444444444";
const APP: &str = "tap[bot]";
const FORMULA: &str = "  url \"https://github.com/o/source/releases/download/1.0/tool.zip\"\n  license \"MIT\"\n\nend\n";
const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Case {
    #[default]
    Clean,
    OwnerMerge,
    LostReadback,
    LostPushReply,
    ResavedIntent,
    ReplacedIntent,
    ReplacedPublication,
    WrongAuthor,
    OtherPath,
    StaleCheck,
    MissingCheck,
    OtherPublisher,
    SameStatus,
    Rotate,
    FailedCheck,
    FailedStatus,
    ChangedHead,
    NoStanza,
    Bottle,
    FalseMerge,
}

struct State {
    main: &'static str,
    head: &'static str,
    pushes: usize,
    moves: usize,
    lost: bool,
    updates: usize,
    checked: Vec<&'static str>,
    formulas: Vec<&'static str>,
}

struct Remote {
    case: Case,
    state: Mutex<State>,
    race: Option<tokio::sync::Barrier>,
    store: MemoryReleaseStore,
    files: Mutex<Option<(std::path::PathBuf, std::path::PathBuf)>>,
}

impl Remote {
    async fn version(&self) -> (VersionRecord, u64) {
        self.store
            .load_version("tool")
            .await
            .unwrap()
            .unwrap_or_else(|| {
                (
                    serde_json::from_value(json!({
                        "next":"1.0", "tag":"1.0", "release_commit":BASE,
                        "publication":{"id":"version-1","tag":"1.0","release_commit":BASE,"stored_at":"fixture"}
                    })).unwrap(),
                    0,
                )
            })
    }

    fn new(case: Case) -> Self {
        Self {
            case,
            state: Mutex::new(State {
                main: BASE,
                head: HEAD,
                pushes: 0,
                moves: 0,
                lost: false,
                updates: 0,
                checked: vec![],
                formulas: vec![],
            }),
            race: None,
            store: MemoryReleaseStore::new(),
            files: Mutex::default(),
        }
    }

    async fn run(&self) -> Result<u64> {
        self.verify(true).await
    }

    async fn verify(&self, land: bool) -> Result<u64> {
        self.verify_with_settings(land, settings()).await
    }

    async fn verify_with_settings(&self, land: bool, mut s: Settings) -> Result<u64> {
        s.tap.repo = "packages".into();
        s.tap.pr_author = Some(APP.into());
        let api = tempfile::NamedTempFile::new().unwrap();
        let push = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(api.path(), "fixture-fleet").unwrap();
        std::fs::write(push.path(), "fixture-release").unwrap();
        s.tap.api_token_file = Some(api.path().display().to_string());
        s.tap.push_token_file = Some(push.path().display().to_string());
        *self.files.lock().unwrap() = Some((api.path().into(), push.path().into()));
        let source = BumpRepo::resolve(&s, "tool")?;
        let configured_repo = "Packages";
        let target = super::super::resolve_authorized_tap(self, &source, &s, configured_repo)?;
        let bottle = matches!(self.case, Case::NoStanza | Case::Bottle).then(|| {
            serde_json::from_value(json!({
                "workflow":"bottle.yml", "tag":"arm64", "anchor":"  license \"MIT\"\n\n"
            }))
            .unwrap()
        });
        let tap = Tap {
            target: &target,
            configured_repo,
            branch: "release/tool",
            formula: "tool",
            expected: FORMULA,
            checks: &["linux".into()],
            land,
            bottle: bottle.as_ref(),
            digest: Some(DIGEST),
        };
        let interval = Duration::from_secs(10);
        let (mut rec, mut rev) = self.version().await;
        let saved = rec.rest.get("tap").cloned();
        let mut journal = VersionTapJournal {
            store: &self.store,
            repo: "tool",
            rec: &mut rec,
            rev: &mut rev,
        };
        tap.verify(
            self,
            &s,
            Guard::new(None, None),
            tokio::time::Instant::now() + 4 * interval,
            interval,
            Checkpoint {
                key: "tap".into(),
                saved: saved.as_ref(),
                journal: &mut journal,
            },
        )
        .await
    }
}

impl Gh for Remote {
    async fn exec(&self, _: Vec<String>, _: Option<Vec<u8>>) -> Result<Output> {
        panic!("used the source credential on the tap")
    }

    async fn exec_with_token(
        &self,
        args: Vec<String>,
        input: Option<Vec<u8>>,
        token: Option<&str>,
    ) -> Result<Output> {
        let mut state = self.state.lock().unwrap();
        let rotated = self.case == Case::Rotate && state.lost;
        assert_eq!(
            token,
            Some(if rotated {
                "fresh-fleet"
            } else {
                "fixture-fleet"
            })
        );
        let State { main, head, .. } = *state;
        let route = if input.is_some() {
            &args[3]
        } else {
            args.last().unwrap()
        };
        let route = route.strip_prefix("repos/hhenson/packages/").unwrap();
        let body = match route {
            p if p.starts_with("pulls?") => json!([{"number":8,"head":{"sha":head}}]),
            "pulls/8" => {
                // GitHub may still show the PR open after the push.
                let reported = self.case == Case::FalseMerge;
                let changed = self.case == Case::ChangedHead && !state.checked.is_empty();
                // The PR retains its opening base even after main and the branch advance.
                let repo = json!({"full_name":"hhenson/packages"});
                json!({
                    "changed_files":if self.case == Case::OtherPath {2} else {1},
                    "number":8, "user":{"login":if self.case == Case::WrongAuthor {"owner"} else {APP}},
                    "state":if reported {"closed"} else {"open"}, "merged":reported, "draft":false,
                    "base":{"sha":BASE,"repo":repo,"ref":"main"},
                    "head":{"sha":if changed {UPDATED} else {head},"repo":repo,"ref":"release/tool"},
                })
            }
            "pulls/8/files?per_page=2" => json!([
                {"filename":"Formula/tool.rb","status":"modified"},
                {"filename":"README","status":"modified"}
            ]),
            "pulls/8/update-branch" => {
                assert_eq!(args[2], "PUT");
                assert_eq!(
                    serde_json::from_slice::<Value>(&input.unwrap()).unwrap(),
                    json!({"expected_head_sha":HEAD})
                );
                assert_eq!((main, head), (OWNER, HEAD));
                state.updates += 1;
                state.head = UPDATED;
                json!({"message":"scheduled"})
            }
            "git/ref/heads/main" => {
                if self.case == Case::LostReadback && main == HEAD && !state.lost {
                    state.lost = true;
                    return Err(invalid("remote diagnostic"));
                }
                json!({"object":{"sha":main}})
            }
            p if p == format!("compare/{HEAD}...{OWNER}?per_page=1") => {
                let contains = state.moves > 0;
                json!({"base_commit":{"sha":HEAD},"merge_base_commit":{"sha":if contains {HEAD} else {BASE}},
                    "status":if contains {"ahead"} else {"diverged"}})
            }
            p if p == format!("compare/{main}...{head}?per_page=1") => {
                let stale = main == OWNER && head == HEAD;
                json!({"base_commit":{"sha":main}, "merge_base_commit":{"sha":if stale {BASE} else {main}},
                    "status":if stale {"diverged"} else {"ahead"}})
            }
            p if p.starts_with("git/trees/") => {
                let candidate = p == format!("git/trees/{head}?recursive=1");
                assert!(candidate || p == format!("git/trees/{main}?recursive=1"));
                let mut tree = vec![
                    json!({"path":"Formula/tool.rb","mode":"100644","type":"blob","sha":if candidate {head} else {BASE}}),
                ];
                if self.case == Case::OtherPath && candidate {
                    tree.push(json!({"path":"README","type":"blob","mode":"100644","sha":head}));
                }
                json!({"truncated":false,"tree":tree})
            }
            p if p == format!("contents/Formula/tool.rb?ref={head}") => {
                state.formulas.push(head);
                let formula = if self.case == Case::Bottle {
                    let stanza = format!(
                        "  bottle do\n    root_url \"https://github.com/o/source/releases/download/1.0\"\n    sha256 arm64: \"{DIGEST}\"\n  end"
                    );
                    crate::tap::place_stanza(FORMULA, &stanza, "  license \"MIT\"\n\n").unwrap()
                } else {
                    FORMULA.into()
                };
                serde_json::from_str(&super::super::tests::file(&formula)).unwrap()
            }
            "pulls/8/commits?per_page=100" => json!([{"sha": OWNER}, {"sha":HEAD}]),
            p if p == format!("contents/Formula/tool.rb?ref={OWNER}") => {
                serde_json::from_str(&super::super::tests::file(FORMULA)).unwrap()
            }
            p if p.starts_with(&format!("commits/{head}/check-runs?")) => {
                state.checked.push(head);
                let pending = (head == UPDATED
                    && state.checked.iter().filter(|&&h| h == UPDATED).count() == 1)
                    || (self.case == Case::Rotate && !rotated);
                let mut runs = vec![json!({
                    "head_sha":if self.case == Case::StaleCheck {BASE} else {head},
                    "app":{"slug":if self.case == Case::OtherPublisher {"another"} else {"github-actions"}},
                    "name":if matches!(self.case, Case::MissingCheck | Case::SameStatus) {"other"} else {"linux"},
                    "status":if pending {"in_progress"} else {"completed"}, "conclusion":"success"
                })];
                if self.case == Case::FailedCheck {
                    runs.push(json!({"name":"other","head_sha":head,"status":"completed","conclusion":"failure"}));
                }
                json!({"check_runs":runs,"total_count":runs.len()})
            }
            p if p.starts_with(&format!("commits/{head}/status?")) => {
                if self.case == Case::Rotate && !rotated {
                    let files = self.files.lock().unwrap();
                    let (api, push) = files.as_ref().unwrap();
                    std::fs::write(api, "fresh-fleet").unwrap();
                    std::fs::write(push, "fresh-release").unwrap();
                    state.lost = true;
                }
                let failed = self.case == Case::FailedStatus;
                let statuses = if failed {
                    vec![json!({"context":"other","state":"failure"})]
                } else if self.case == Case::SameStatus {
                    vec![json!({"context":"linux","state":"success"})]
                } else {
                    vec![]
                };
                json!({"sha":head,"statuses":statuses,"total_count":statuses.len(),"state":if failed {"failure"} else {"success"}})
            }
            _ => panic!("unexpected tap operation {args:?}"),
        };
        Ok(Output {
            ok: true,
            stdout: body.to_string(),
            ..Default::default()
        })
    }

    async fn update_branch_if(
        &self,
        update: &BranchUpdate<'_>,
        guards: &[Guard<'_>],
    ) -> Result<BranchUpdated> {
        assert_eq!(
            update.token,
            Some(if self.case == Case::Rotate {
                "fresh-release"
            } else {
                "fixture-release"
            })
        );
        let (mut record, revision) = self.version().await;
        let intent = &record.rest["tap"];
        assert_eq!(intent["base"], update.expected);
        assert_eq!(intent["head"], update.commit.unwrap());
        assert_eq!(intent["confirmed"], false);
        assert_eq!(update.url, "https://github.com/hhenson/packages.git");
        assert_eq!(update.branch, "main");
        assert_eq!(guards.len(), 1);
        if matches!(
            self.case,
            Case::ResavedIntent | Case::ReplacedIntent | Case::ReplacedPublication
        ) {
            // A second publisher checkpoints and then stops. The pusher's
            // confirmation must lose its first CAS and reload the winner.
            let publication = record.publication.as_mut().unwrap();
            match self.case {
                Case::ReplacedIntent => record.rest["tap"]["head"] = UPDATED.into(),
                Case::ReplacedPublication => publication.id = "version-2".into(),
                _ => {
                    publication.runs.push(73);
                    publication.dispatches.push(Dispatch {
                        workflow: "Release".into(),
                        at: "2026-12-12T08:00:00Z".into(),
                    });
                }
            }
            self.store
                .save_version("tool", &record, revision)
                .await
                .unwrap();
            assert!(matches!(
                self.store.save_version("tool", &record, revision).await,
                Err(Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
            ));
        }
        if let Some(barrier) = &self.race {
            barrier.wait().await;
        }
        let mut state = self.state.lock().unwrap();
        state.pushes += 1;
        assert_eq!(update.commit, Some(state.head));
        assert_eq!(
            update.expected,
            if state.head == HEAD { BASE } else { OWNER }
        );
        if self.case == Case::OwnerMerge && state.pushes == 1 {
            state.main = OWNER;
        }
        if state.main == state.head {
            return Ok(BranchUpdated::AlreadyThere);
        }
        if state.main != update.expected {
            return Err(invalid("lease refused"));
        }
        state.main = state.head;
        state.moves += 1;
        if self.case == Case::LostPushReply {
            return Err(invalid("reply lost"));
        }
        Ok(BranchUpdated::Done)
    }
}

#[tokio::test(start_paused = true)]
async fn stale_at_first_read_uses_live_main_despite_the_opening_base() {
    let remote = Remote::new(Case::Clean);
    remote.state.lock().unwrap().main = OWNER;
    assert_eq!(remote.run().await.unwrap(), 8);
    let (record, _) = remote.version().await;
    assert_eq!(record.rest["tap"]["base"], OWNER);
    assert_eq!(record.rest["tap"]["head"], UPDATED);
    let s = remote.state.lock().unwrap();
    assert_eq!((s.main, s.moves, s.updates), (UPDATED, 1, 1));
    assert_eq!(s.formulas, [UPDATED]);
    assert_eq!(s.checked, [UPDATED, UPDATED]);
}

#[tokio::test(start_paused = true)]
async fn owner_advances_base_with_fixed_head_then_rerun_refreshes_and_rechecks_once() {
    let remote = Remote::new(Case::OwnerMerge);
    let error = remote.run().await.unwrap_err();
    assert!(error.to_string().contains("rerun"), "{error}");
    {
        let s = remote.state.lock().unwrap();
        assert_eq!((s.main, s.head, s.moves, s.updates), (OWNER, HEAD, 0, 0));
    }
    assert_eq!(remote.run().await.unwrap(), 8);
    let s = remote.state.lock().unwrap();
    assert_eq!((s.main, s.moves, s.updates), (UPDATED, 1, 1));
    assert_eq!(s.formulas, [HEAD, UPDATED]);
    assert_eq!(s.checked, [HEAD, UPDATED, UPDATED]);
}

#[tokio::test(start_paused = true)]
async fn tap_checkpoint_survives_a_profile_alias_change_but_not_a_changed_destination() {
    let mut s = settings();
    let mut old = crate::bump::TargetIdentity::of(&s.resolved_repo("packages"));
    old.profile_id = "old-public".into();
    let mut forge = hgl_ai_config::Forge::default();
    forge.profiles.insert(
        old.profile_id.clone(),
        hgl_ai_config::ForgeProfile {
            provider: old.provider,
            owner: old.owner.clone(),
            api_base: old.api_base.clone(),
            web_base: old.web_base.clone(),
            clone_url: format!("{}/{{owner}}/{{repo}}.git", old.web_base),
        },
    );
    s.forge = Some(forge);
    check_checkpoint_recovery(s, old).await;
}

#[tokio::test(start_paused = true)]
async fn legacy_checkpoint_preserves_the_release_target_spelling_outside_the_inventory() {
    let s = settings();
    assert!(!s.resolved_repos.contains_key("packages"));
    for repo in ["packages", "Packages"] {
        let old = crate::bump::TargetIdentity::of(&s.resolved_repo(repo));
        assert_eq!(old.profile_id, "legacy");
        assert_eq!(old.repo, repo);
        check_checkpoint_recovery(s.clone(), old).await;
    }
}

async fn check_checkpoint_recovery(s: Settings, old: crate::bump::TargetIdentity) {
    let remote = Remote::new(Case::LostReadback);
    assert!(matches!(remote.run().await, Err(Error::LandingStopped(_))));
    let (mut record, rev) = remote.version().await;
    // Reproduce #1849's hash independently of the current verifier.
    let fingerprint = |identity: &crate::bump::TargetIdentity| {
        let mut identity = json!(identity);
        identity.as_object_mut().unwrap().remove("git_digest");
        crate::tap::sha256_hex(
            json!([
                identity,
                "release/tool",
                "Formula/tool.rb",
                APP,
                FORMULA,
                null,
                DIGEST,
                ["linux"]
            ])
            .to_string()
            .as_bytes(),
        )
    };
    let mut canonical = old.clone();
    canonical.profile_id.clear();
    canonical.repo.make_ascii_lowercase();
    assert_eq!(record.rest["tap"]["target"], fingerprint(&canonical));
    let mut other = old.clone();
    other.owner = "elsewhere".into();
    record.rest["tap"]["target"] = fingerprint(&other).into();
    let rev = remote
        .store
        .save_version("tool", &record, rev)
        .await
        .unwrap();
    let error = remote
        .verify_with_settings(true, s.clone())
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("differs from the verified target")
    );
    record.rest["tap"]["target"] = fingerprint(&old).into();
    remote
        .store
        .save_version("tool", &record, rev)
        .await
        .unwrap();
    assert_eq!(
        remote.verify_with_settings(true, s.clone()).await.unwrap(),
        8
    );
    let (confirmed, _) = remote.version().await;
    assert_eq!(confirmed.rest["tap"]["confirmed"], true);
    assert_eq!(confirmed.rest["tap"]["target"], fingerprint(&old));
    remote.state.lock().unwrap().main = OWNER;
    assert_eq!(remote.verify_with_settings(true, s).await.unwrap(), 8);
    assert_eq!(remote.state.lock().unwrap().pushes, 1);
}

#[tokio::test(start_paused = true)]
async fn readback_is_proof_even_with_lost_reply_and_restart_before_record() {
    let remote = Remote::new(Case::LostReadback);
    assert!(matches!(remote.run().await, Err(Error::LandingStopped(_))));
    assert_eq!(remote.run().await.unwrap(), 8);
    assert_eq!(remote.version().await.0.rest["tap"]["confirmed"], true);
    remote.state.lock().unwrap().main = OWNER;
    assert_eq!(remote.run().await.unwrap(), 8);
    {
        let state = remote.state.lock().unwrap();
        assert_eq!((state.moves, state.pushes), (1, 1));
    }
    let uncertain = Remote::new(Case::LostReadback);
    assert!(matches!(
        uncertain.run().await,
        Err(Error::LandingStopped(_))
    ));
    uncertain.state.lock().unwrap().main = OWNER;
    assert!(matches!(
        uncertain.run().await,
        Err(Error::LandingStopped(_))
    ));
    {
        let s = uncertain.state.lock().unwrap();
        assert_eq!((s.pushes, s.updates), (1, 0));
    }

    let lost = Remote::new(Case::LostPushReply);
    assert_eq!(lost.run().await.unwrap(), 8);
    lost.state.lock().unwrap().main = OWNER;
    assert_eq!(lost.run().await.unwrap(), 8);
    assert_eq!(lost.state.lock().unwrap().pushes, 1);
    assert_eq!(lost.state.lock().unwrap().moves, 1);
}

#[tokio::test(start_paused = true)]
async fn readback_reconciles_only_the_same_intent_after_a_stale_cas() {
    let remote = Remote::new(Case::ResavedIntent);
    assert_eq!(remote.run().await.unwrap(), 8);
    let (record, revision) = remote.version().await;
    assert_eq!(revision, 3);
    let publication = record.publication.unwrap();
    assert_eq!(publication.runs, [73]);
    assert_eq!(publication.dispatches.len(), 1);
    assert_eq!(publication.dispatches[0].workflow, "Release");
    assert_eq!(record.rest["tap"]["confirmed"], true);
    remote.state.lock().unwrap().main = OWNER;
    assert_eq!(remote.run().await.unwrap(), 8);
    assert_eq!(remote.state.lock().unwrap().pushes, 1);

    let other = Remote::new(Case::ReplacedIntent);
    assert!(matches!(other.run().await, Err(Error::LandingStopped(_))));
    let (record, revision) = other.version().await;
    assert_eq!(revision, 2);
    assert_eq!(record.rest["tap"]["head"], UPDATED);
    assert_eq!(record.rest["tap"]["confirmed"], false);

    let replaced = Remote::new(Case::ReplacedPublication);
    assert!(matches!(
        replaced.run().await,
        Err(Error::LandingStopped(_))
    ));
    let (record, revision) = replaced.version().await;
    assert_eq!(revision, 2);
    assert_eq!(record.publication.unwrap().id, "version-2");
    assert_eq!(record.rest["tap"]["confirmed"], false);
}

#[tokio::test(start_paused = true)]
async fn racing_commands_both_observe_one_conditional_move() {
    let mut remote = Remote::new(Case::Clean);
    remote.race = Some(tokio::sync::Barrier::new(2));
    let (one, two) = tokio::join!(remote.run(), remote.run());
    assert_eq!((one.unwrap(), two.unwrap()), (8, 8));
    let s = remote.state.lock().unwrap();
    assert_eq!((s.main, s.pushes, s.moves), (HEAD, 2, 1));
}

#[tokio::test(start_paused = true)]
async fn invalid_identity_tree_checks_or_bottle_never_reach_the_push() {
    for case in [
        Case::WrongAuthor,
        Case::OtherPath,
        Case::ChangedHead,
        Case::StaleCheck,
        Case::MissingCheck,
        Case::SameStatus,
        Case::OtherPublisher,
        Case::FailedCheck,
        Case::FailedStatus,
        Case::NoStanza,
        Case::FalseMerge,
    ] {
        let remote = Remote::new(case);
        assert!(remote.run().await.is_err());
        let s = remote.state.lock().unwrap();
        assert_eq!((s.main, s.pushes, s.updates), (BASE, 0, 0));
    }
}

#[tokio::test(start_paused = true)]
async fn bottle_target_uses_its_own_tag_and_verifies_first_commit() {
    let remote = Remote::new(Case::Bottle);
    assert_eq!(remote.run().await.unwrap(), 8);
    assert_eq!(remote.state.lock().unwrap().main, HEAD);
}

#[tokio::test(start_paused = true)]
async fn first_run_at_main_cannot_adopt_an_unverified_pair_or_skip_files() {
    let remote = Remote::new(Case::OtherPath);
    remote.state.lock().unwrap().main = HEAD;
    assert!(
        remote
            .verify(false)
            .await
            .unwrap_err()
            .to_string()
            .contains("only the configured formula")
    );
    assert!(
        remote
            .run()
            .await
            .unwrap_err()
            .to_string()
            .contains("without a matching verified landing")
    );
    assert_eq!(remote.state.lock().unwrap().pushes, 0);
}

#[tokio::test(start_paused = true)]
async fn checks_and_push_pick_up_replaced_grants_after_waiting() {
    let remote = Remote::new(Case::Rotate);
    assert_eq!(remote.run().await.unwrap(), 8);
    assert_eq!(remote.state.lock().unwrap().checked, [HEAD, HEAD]);
}
