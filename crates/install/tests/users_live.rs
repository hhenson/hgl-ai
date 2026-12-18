//! Hub users against a real `nats-server` from `PATH`, started with the rendered
//! `nats.conf`: each role's permissions hold, and no seat can make a note or thread event
//! that a seat's inbox or the console accepts as the owner's (OWN-5). Integration tier
//! only (hgl-ai#305, hgl-ai#937): a missing `nats-server` fails the test.

#![cfg(feature = "integration-tests")]

use std::process::Command;
use std::time::{Duration, Instant};

use futures::StreamExt;
use hgl_ai_bus::{Bus, BusError, Credential};
use hgl_ai_install::nats::{Auth, Websocket, render_conf_ws};
use hgl_ai_install::users::{Registry, Role};
use hgl_ai_proto::{KV_SCREEN, Kind, MetricsSample, Note, Seat};
use hgl_ai_test_hub::{HubOptions, TestHub};

/// The conf line that has nats-server write its ports file into `dir`.
fn ports_file_dir(dir: &std::path::Path) -> String {
    format!("ports_file_dir: {:?}\n", dir.display().to_string())
}

struct Hub {
    _inner: TestHub,
    _dir: tempfile::TempDir,
    url: String,
    creds: std::collections::BTreeMap<&'static str, Credential>,
    reg: std::sync::Mutex<Registry>,
    conf: std::path::PathBuf,
    store: std::path::PathBuf,
    /// Where its nats-server writes its ports file.
    ports_dir: std::path::PathBuf,
    port: u16,
    /// One account per role (hgl-ai#141), not one account with permissions.
    accounts: bool,
    /// The WebSocket listener the console's page reads through.
    ws: Websocket,
    /// Set once JetStream in HUB has answered an account info probe (hgl-ai#1971).
    js_ready: std::sync::atomic::AtomicBool,
}

impl Hub {
    fn start() -> Option<Hub> {
        Hub::start_with(|_, conf| conf)
    }

    /// The hub with `edit` applied to its rendered `nats.conf`.
    fn start_with(edit: impl Fn(&Registry, String) -> String) -> Option<Hub> {
        Hub::start_layout(false, &[], edit)
    }

    /// The hub with one account per role (hgl-ai#141).
    fn accounts() -> Option<Hub> {
        Hub::start_layout(true, &[], |_, conf| conf)
    }

    /// [`Hub::accounts`] with the users `omit` not in the registry yet (their credentials
    /// are issued): roles that have no user.
    fn accounts_without(omit: &[&str]) -> Option<Hub> {
        Hub::start_layout(true, omit, |_, conf| conf)
    }

    fn auth(accounts: bool, reg: &Registry) -> Auth<'_> {
        if accounts {
            Auth::Accounts(reg)
        } else {
            Auth::Users(reg)
        }
    }

    fn start_layout(
        accounts: bool,
        omit: &[&str],
        edit: impl Fn(&Registry, String) -> String,
    ) -> Option<Hub> {
        hgl_ai_test_hub::nats_server(cfg!(feature = "integration-tests"))?;
        let d = tempfile::tempdir().unwrap();
        let mut reg = Registry::default();
        let mut creds = std::collections::BTreeMap::new();
        for (name, role) in [
            ("operator", Role::HostRestart),
            ("alpha-host", Role::Host),
            ("beta-host", Role::Host),
            ("deploy_chief", Role::Host),
            ("build-1", Role::Seat),
            ("hub-lander", Role::Lander),
            ("hub-controller", Role::Controller),
            ("hub-coord", Role::Coord),
            ("lab1-builder", Role::Builder),
            ("console", Role::Console),
            ("viewer", Role::Viewer),
            ("hub-admin", Role::Admin),
            ("lab2", Role::Seat),
            ("hub-slack", Role::Slack),
            ("screen", Role::Screen),
            ("screen-rules", Role::ScreenRules),
            ("precheck-rules", Role::PrecheckRules),
            ("precheck", Role::Precheck),
            ("controller-bridge", Role::ControllerBridge),
            ("scheduler", Role::Scheduler),
            ("forge-adaptor", Role::ForgeAdaptor),
            ("forge-backup", Role::ForgeBackup),
            ("review-recipe", Role::ReviewRecipe),
        ] {
            let text = reg.issue(name, role, false).unwrap();
            creds.insert(name, hgl_ai_bus::parse_credential(&text).unwrap().unwrap());
        }
        for name in omit {
            assert!(reg.remove(name), "{name}");
        }
        let mut ws = Websocket {
            port: 0,
            origins: vec!["http://localhost".into()],
        };
        let store = d.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let rendered = edit(
            &reg,
            render_conf_ws(
                "127.0.0.1",
                0,
                &store,
                &Hub::auth(accounts, &reg),
                Some(&ws),
            ),
        );
        let inner = HubOptions::conf(rendered)
            .dir(d.path())
            .require(cfg!(feature = "integration-tests"))
            .try_start()?;
        let url = inner.url().to_string();
        let port = inner.port();
        ws.port = inner.ws_port().expect("websocket listener port");
        let conf_path = inner.conf_path().to_path_buf();
        let ports_dir = inner.ports_dir().to_path_buf();
        Some(Hub {
            _inner: inner,
            _dir: d,
            url,
            creds,
            reg: std::sync::Mutex::new(reg),
            conf: conf_path,
            store,
            ports_dir,
            port,
            accounts,
            ws,
            js_ready: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Rewrite `nats.conf` from the registry and reload the hub as `server user add`
    /// does: SIGHUP through the pid file, then the probe key only this file holds (the
    /// one-account layout; the accounts layout has no probe and gets time instead).
    fn reload(&self) {
        let probe = nkeys::KeyPair::new_user();
        self.reload_with(Some(&probe.public_key()));
        if self.accounts {
            std::thread::sleep(Duration::from_millis(500));
        } else {
            let seed = probe.seed().unwrap();
            assert!(
                hgl_ai_install::sys::probe_hub(&self.url, &seed, Duration::from_secs(10)),
                "the hub serves the reloaded nats.conf"
            );
        }
    }

    /// Write `nats.conf` from the registry with `probe` and SIGHUP the hub.
    fn reload_with(&self, probe: Option<&str>) {
        let reg = Registry {
            probe: probe.map(String::from),
            ..self.reg.lock().unwrap().clone()
        };
        std::fs::write(
            &self.conf,
            render_conf_ws(
                "127.0.0.1",
                self.port,
                &self.store,
                &Hub::auth(self.accounts, &reg),
                Some(&self.ws),
            ) + &ports_file_dir(&self.ports_dir),
        )
        .unwrap();
        let env = hgl_ai_install::Env::with_profile(
            self.conf.with_file_name("config.toml"),
            hgl_ai_config::install::InstallProfile::legacy().clone(),
        )
        .unwrap();
        let sys = hgl_ai_install::RealSystem::new(env);
        assert!(hgl_ai_install::service::reload_hub(&sys, &self.conf, &self.store).unwrap());
    }

    async fn ensure_jetstream_ready(&self) {
        use std::sync::atomic::Ordering;
        if !self.js_ready.load(Ordering::Acquire) {
            self.admin_js().await.query_account().await.unwrap();
            self.js_ready.store(true, Ordering::Release);
        }
    }

    async fn bus(&self, who: &str) -> Bus {
        if who == "hub-admin" {
            self.ensure_jetstream_ready().await;
        }
        Bus::connect_with(&self.url, Some(self.creds[who].clone()))
            .await
            .unwrap()
    }

    fn seed(&self, who: &str) -> String {
        let Credential::Nkey { seed, .. } = self.creds[who].clone() else {
            unreachable!()
        };
        seed
    }

    /// A plain client of `who`, with its own inbox prefix as the bus sets it.
    async fn raw(&self, who: &str) -> async_nats::Client {
        self.raw_with(who, async_nats::ConnectOptions::new()).await
    }

    /// `who`, connected with `opts` (an event callback) and its own inbox prefix.
    async fn raw_with(&self, who: &str, opts: async_nats::ConnectOptions) -> async_nats::Client {
        opts.custom_inbox_prefix(self.inbox(who))
            .nkey(self.seed(who))
            .connect(&self.url)
            .await
            .unwrap()
    }

    /// The inbox prefix of `who`'s replies.
    fn inbox(&self, who: &str) -> String {
        self.creds[who].inbox_prefix().unwrap()
    }

    /// What `doctor` asks the hub (`hub inboxes`): may `who`'s credential, as a host's
    /// `hub.token`, subscribe to `_INBOX.>`? The credential is supplied explicitly so a
    /// caller's `HGL_AI_HUB_CREDENTIAL` cannot select another (hgl-ai#739).
    async fn shared_inbox(&self, who: &str, bare: bool) -> Option<bool> {
        use hgl_ai_install::Hub as _;
        let mut cfg = hgl_ai_config::Config::new("t");
        cfg.hub.url = self.url.clone();
        hgl_ai_install::BusHub
            .shared_inbox_credential(&cfg, self.cred(who, bare))
            .await
    }

    /// The viewer as the page connects: its own inbox prefix.
    async fn viewer(&self) -> async_nats::Client {
        self.raw_with(
            "viewer",
            async_nats::ConnectOptions::new().custom_inbox_prefix(hgl_ai_proto::VIEWER_INBOX),
        )
        .await
    }
}

#[tokio::test]
async fn active_configuration_writes_require_the_lander_or_admin() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let lander = hub.bus("hub-lander").await;
        let seat = hub.bus("build-1").await;
        let controller = hub.bus("hub-controller").await;
        let bridge = hub.bus("controller-bridge").await;
        // The build epoch follows the landing lease on both layouts.
        // Moving it can fence an import but cannot grant configuration writes.
        let fence = hgl_ai_bus::LandingBuildFence::install(&lander, "Beta", "one", 0)
            .await
            .unwrap();
        let key = "release.beta";
        let initial = fence.update(&lander, key, b"first", 0).await.unwrap();
        assert!(matches!(
            fence.update(&lander, key, b"stale", 0).await,
            Err(hgl_ai_bus::BusError::Conflict { .. })
        ));
        let epoch = seat.build_revision("landing.beta").await.unwrap();
        hgl_ai_bus::LandingBuildFence::install(&seat, "beta", "two", epoch)
            .await
            .unwrap();
        assert!(matches!(
            fence.update(&lander, key, b"late", initial).await,
            Err(hgl_ai_bus::BusError::LeaseLost { .. })
        ));
        assert_eq!(lander.build_revision(key).await.unwrap(), initial);
        for key in ["recipe.alpha", "release.alpha"] {
            let first = lander.build_update(key, b"initial", 0).await.unwrap();
            let second = lander.build_update(key, b"updated", first).await.unwrap();
            assert!(matches!(
                lander.build_update(key, b"stale", first).await,
                Err(hgl_ai_bus::BusError::Conflict { .. })
            ));
            assert!(seat.build_update(key, b"seat", second).await.is_err());
            // The controller's review grant never reaches the active configuration.
            for who in [&controller, &bridge] {
                assert!(who.build_update(key, b"other", second).await.is_err());
                assert!(who.build_del(key).await.is_err());
            }
            assert_eq!(
                admin.build_get(key).await.unwrap().unwrap().value,
                b"updated"
            );
        }
        // A review import is the lander's and the controller's (hgl-ai#866). A seat's, the
        // controller bridge's and the other roles' are refused, and the active gate recipe
        // is untouched by any of them.
        for (who, text) in [
            (&lander, &b"by lander"[..]),
            (&controller, b"by controller"),
        ] {
            who.build_put("review-recipe.alpha", text).await.unwrap();
        }
        for (who, name) in [
            (&seat, "seat"),
            (&bridge, "controller-bridge"),
            (&hub.bus("hub-coord").await, "coord"),
            (&hub.bus("lab1-builder").await, "builder"),
        ] {
            assert!(
                who.build_put("review-recipe.alpha", b"unreviewed")
                    .await
                    .is_err(),
                "accounts {accounts}: {name} wrote a review recipe"
            );
        }
        assert_eq!(
            admin
                .build_get("review-recipe.alpha")
                .await
                .unwrap()
                .unwrap()
                .value,
            b"by controller"
        );
        // Everyone still reads review recipes by revision.
        let rev = admin
            .build_get("review-recipe.alpha")
            .await
            .unwrap()
            .unwrap()
            .revision;
        assert!(
            seat.build_get_revision("review-recipe.alpha", rev)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            admin
                .build_get("recipe.alpha")
                .await
                .unwrap()
                .unwrap()
                .value,
            b"updated"
        );
        let delegated = hub.bus("review-recipe").await;
        assert!(
            delegated
                .build_put("recipe.alpha", b"active")
                .await
                .is_err()
        );
        assert!(delegated.build_put("run.alpha", b"run").await.is_err());
        let review = delegated
            .build_put("review-recipe.alpha", b"verified")
            .await;
        if accounts {
            assert_eq!(
                seat.build_get_revision("review-recipe.alpha", review.unwrap())
                    .await
                    .unwrap()
                    .unwrap()
                    .value,
                b"verified"
            );
        } else {
            assert!(review.is_err());
        }
        admin
            .build_put("review-recipe.alpha", b"review")
            .await
            .unwrap();
    }
}

/// hgl-ai#736: only the coordinator writes the per-PR author ledgers (`authors.>`), in both
/// layouts. In the accounts layout a seat's, builder's or lander's bucket-wide
/// `HGL_STATE.>` import covers the keys, so the account's own deny is what refuses them.
/// (The accounts write sweep cannot see this: it subtracts every pattern a role's rows
/// cover.) Integration tier (hgl-ai#305): it needs `nats-server`, which the recipe step
/// `author-ledger-integration` declares, so a missing broker is not a pass.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn author_ledger_writes_require_the_coord() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            panic!("the integration tier needs nats-server on PATH");
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let coord = hub.bus("hub-coord").await;
        let caps = hgl_ai_proto::capacity::KEY;
        coord.state_create(caps, "observed").await.unwrap();
        let seat = hub.bus("build-1").await;
        assert!(seat.state_put(caps, "forged").await.is_err());
        assert_eq!(
            seat.state_get(caps).await.unwrap().unwrap().value,
            "observed"
        );
        // The operator inbox snapshot suppresses owner pages (hgl-ai#2110).
        let operator = hgl_ai_proto::KEY_COORD_OPERATOR;
        coord.state_create(operator, "observed").await.unwrap();
        assert!(seat.state_put(operator, "forged").await.is_err());
        assert_eq!(
            seat.state_get(operator).await.unwrap().unwrap().value,
            "observed"
        );
        let heads = hgl_ai_proto::KEY_COORD_TASK_HEADS;
        let rev = coord.state_create(heads, "{}").await.unwrap();
        assert!(seat.state_put(heads, "forged").await.is_err());
        assert!(seat.state_update(heads, "forged", rev).await.is_err());
        assert!(seat.state_del(heads).await.is_err());
        assert_eq!(seat.state_get(heads).await.unwrap().unwrap().value, "{}");
        coord.state_update(heads, "observed", rev).await.unwrap();
        let key = "authors.alpha.7";
        let first = coord.state_create(key, "family gpt\n").await.unwrap();
        let mut others = vec!["build-1", "lab2", "lab1-builder", "hub-lander"];
        if accounts {
            others.push("console");
        }
        for who in others {
            let b = hub.bus(who).await;
            let what = format!("accounts {accounts}: {who}");
            // Every write kind a ledger takes is refused ...
            let wrote = [
                b.state_put(key, "family claude\n").await.is_ok(),
                b.state_update(key, "family claude\n", first).await.is_ok(),
                b.state_create("authors.alpha.8", "family claude\n")
                    .await
                    .is_ok(),
                b.state_del(key).await.is_ok(),
            ];
            assert_eq!(wrote, [false; 4], "{what}");
            // ... the ledger is untouched, and the rest of the bucket still writes.
            let (entry, rev) = admin.state_last(key).await.unwrap();
            assert_eq!(entry.unwrap().value, "family gpt\n", "{what}");
            assert_eq!(rev, first, "{what}");
            assert!(
                admin.state_get("authors.alpha.8").await.unwrap().is_none(),
                "{what}"
            );
            if who != "console" {
                b.state_put("mode", "normal").await.unwrap();
            }
        }
        // It reads the ledger, as the coordinator's checks need.
        for who in ["build-1", "lab1-builder", "hub-lander"] {
            let b = hub.bus(who).await;
            assert_eq!(
                b.state_get(key).await.unwrap().unwrap().value,
                "family gpt\n",
                "accounts {accounts}: {who}"
            );
        }
        // The coordinator's own write is the one that succeeds.
        let second = coord
            .state_update(key, "family claude\nfamily gpt\n", first)
            .await
            .unwrap();
        assert!(second > first);
        assert_eq!(
            admin.state_get(key).await.unwrap().unwrap().value,
            "family claude\nfamily gpt\n"
        );
    }
}

/// hgl-ai#1861: the controller's and the coordinator's users read the turn records as the
/// console's does, through the ordered consumer `backtest archive` uses; a seat's does not.
#[tokio::test]
async fn turn_records_are_read_by_the_controller_and_the_coord() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        hub.bus("hub-admin").await.provision().await.unwrap();
        let subject = format!("{}.t1", hgl_ai_proto::turns::TURNS_PREFIX);
        hub.admin_js()
            .await
            .publish(subject.clone(), "{}".into())
            .await
            .unwrap()
            .await
            .unwrap();
        for who in ["hub-controller", "hub-coord", "console", "build-1"] {
            let found = hub
                .bus(who)
                .await
                .history_find(
                    hgl_ai_proto::STREAM_TURNS,
                    &subject,
                    chrono::DateTime::UNIX_EPOCH,
                    |_| true,
                )
                .await;
            let what = format!("accounts {accounts}: {who}");
            if who == "build-1" {
                assert!(found.is_err(), "{what}");
            } else {
                assert!(found.unwrap().is_some(), "{what}");
            }
        }
    }
}

/// hgl-ai#721: only the lander publishes the controller's runbook and its history; every
/// other role that writes `HGL_STATE` is refused both keys, in both layouts. (The
/// accounts write sweep cannot see this: a seat's own `HGL_STATE.>` covers the keys.)
#[tokio::test]
async fn controller_runbook_writes_require_the_lander() {
    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            return;
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let lander = hub.bus("hub-lander").await;
        let current = hgl_ai_proto::runbook::KEY;
        let archive = hgl_ai_proto::runbook::revision_key(1);
        lander.state_put(current, "lander").await.unwrap();
        lander.state_create(&archive, "lander").await.unwrap();
        let mut others = vec!["build-1", "hub-coord", "lab1-builder"];
        if accounts {
            others.push("console");
        }
        for who in others {
            let b = hub.bus(who).await;
            let (_, rev) = b.state_last(current).await.unwrap();
            let wrote = [
                b.state_put(current, who).await.is_ok(),
                b.state_replace(current, who, rev).await.is_ok(),
                b.state_put(&archive, who).await.is_ok(),
                b.state_create(&hgl_ai_proto::runbook::revision_key(2), who)
                    .await
                    .is_ok(),
            ];
            assert_eq!(wrote, [false; 4], "accounts {accounts}: {who}");
            // It still reads them, as every controller turn's bridge must.
            assert_eq!(
                b.state_get(current).await.unwrap().unwrap().value,
                "lander",
                "accounts {accounts}: {who}"
            );
        }
        assert_eq!(
            admin.state_get(&archive).await.unwrap().unwrap().value,
            "lander"
        );
        assert!(
            admin
                .state_get(&hgl_ai_proto::runbook::revision_key(2))
                .await
                .unwrap()
                .is_none()
        );
    }
}

/// Sequence plans use the existing whole-bucket readers and narrow writes to the
/// controller, the console and the coordinator's responder (hgl-ai#1466). Check the
/// broker's permissions in both NKey layouts.
#[tokio::test]
async fn sequence_state_uses_existing_reads_and_controller_console_coord_writes() {
    assert_controller_console_state_writes("sequence.plan", &[Role::Coord]).await;
}

#[tokio::test]
async fn usage_dispatch_uses_existing_reads_and_controller_console_writes() {
    assert_controller_console_state_writes(hgl_ai_proto::usage_dispatch::KEY, &[]).await;
}

async fn assert_controller_console_state_writes(key: &str, others: &[Role]) {
    let subject = format!("$KV.HGL_STATE.{key}");
    for accounts in [false, true] {
        let hub = Hub::start_layout(accounts, &[], |_, conf| conf).unwrap();
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let controller = hub.bus("hub-controller").await;
        let console = hub.bus("console").await;
        let initial = controller
            .state_replace(key, "controller value", 0)
            .await
            .unwrap();
        let mut current = console
            .state_replace(key, "console value", initial)
            .await
            .unwrap();
        let write = if accounts {
            local_subject(&subject)
        } else {
            subject.clone()
        };
        let direct = format!("$JS.API.DIRECT.GET.KV_HGL_STATE.{subject}");
        let read = if accounts {
            local_subject(&direct)
        } else {
            direct
        };

        for (role, who) in ROLE_USERS {
            let message = format!("accounts={accounts}, {who} ({role}) on {key}");
            let readable = matches!(
                role,
                Role::Seat
                    | Role::Coord
                    | Role::Builder
                    | Role::Console
                    | Role::Screen
                    | Role::Lander
                    | Role::Controller
            );
            let conn = hub.raw(who).await;
            let got = ask(&conn, &read, serde_json::Value::Null).await;
            assert_eq!(
                got.as_deref(),
                readable.then_some("console value"),
                "{message}"
            );

            if others.contains(&role) {
                let bus = hub.bus(who).await;
                let (_, rev) = bus.state_last(key).await.unwrap();
                current = bus
                    .state_replace(key, "console value", rev)
                    .await
                    .unwrap_or_else(|e| panic!("{message}: {e}"));
            } else if !matches!(role, Role::Controller | Role::Console) {
                let (conn, mut events) = spy(&hub, who).await;
                conn.publish(write.clone(), "forged".into()).await.unwrap();
                conn.flush().await.unwrap();
                let denied = refusals(&mut events, 1).await;
                assert!(
                    denied
                        .iter()
                        .any(|event| event.contains(&format!("\"{write}\""))),
                    "{message}: {denied:?}"
                );
            }
        }
        let held = admin.state_get(key).await.unwrap().unwrap();
        assert_eq!(
            (held.revision, held.value.as_str()),
            (current, "console value")
        );
    }
}

/// hgl-ai#764 (r6 6159253333, r5 6163310921): only the `controller-bridge` hub role writes
/// durable release decisions and notice payloads (`HGL_STATE/inbox.release.>`), in both
/// install layouts, updates are CAS-fenced by revision, and its reader rejects records not
/// signed by its own key. Integration tier (hgl-ai#305): it needs `nats-server`, which the
/// recipe step `controller-release-authority-integration` declares, so a missing broker is
/// not a pass.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn inbox_release_writes_require_the_controller_bridge() {
    use hgl_ai_bus::{
        BusError, InboxRelease, NoticeReason, PendingNotice, ReleaseDecision, ReleaseEntry,
        ReleaseFence, inbox_release_key, inbox_release_notice_slot_key,
    };

    let controller = Seat::new("controller").unwrap();
    let key = inbox_release_key(&controller);
    let other_key = inbox_release_key(&Seat::new("other").unwrap());
    let now =
        chrono::DateTime::<chrono::Utc>::UNIX_EPOCH + chrono::Duration::seconds(1_700_000_000);
    let notice_id = hgl_ai_proto::dead_letter_notice_id(&controller, 7);
    let notice_key = inbox_release_notice_slot_key(&controller, 0);
    let notice = PendingNotice {
        id: notice_id.clone(),
        reason: NoticeReason::DeadLetter,
        wait_for: [7].into(),
        after_seq: 7,
        from: controller.clone(),
        task: None,
        body: format!("[bridge] Dead letter: {}", "x".repeat(60 * 1024)),
        created_at: now,
    };
    let rec = InboxRelease {
        notes_stream: None,
        fence: Some(ReleaseFence {
            generation: 1,
            lease_token: "token-gen-1".into(),
        }),
        decisions: [(
            7,
            ReleaseEntry {
                decision: ReleaseDecision::Ack,
                decided_at: now,
            },
        )]
        .into(),
        notices: [(notice.id.clone(), notice.meta(0, 0))].into(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    let rec2 = InboxRelease {
        notes_stream: None,
        fence: Some(ReleaseFence {
            generation: 2,
            lease_token: "token-gen-2".into(),
        }),
        decisions: [(
            8,
            ReleaseEntry {
                decision: ReleaseDecision::Ack,
                decided_at: now,
            },
        )]
        .into(),
        notices: Default::default(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    let forged = InboxRelease {
        notes_stream: None,
        fence: None,
        decisions: [(
            99,
            ReleaseEntry {
                decision: ReleaseDecision::DeadLetter { notice_id: None },
                decided_at: now,
            },
        )]
        .into(),
        notices: Default::default(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    let notice2_id = hgl_ai_proto::dead_letter_notice_id(&controller, 8);
    let notice2 = PendingNotice {
        id: notice2_id.clone(),
        reason: NoticeReason::DeadLetter,
        wait_for: [8].into(),
        after_seq: 8,
        from: controller.clone(),
        task: None,
        body: "[bridge] Dead letter: replacement reused slot 0".into(),
        created_at: now,
    };

    for accounts in [false, true] {
        let Some(hub) = Hub::start_layout(accounts, &[], |_, conf| conf) else {
            panic!("the integration tier needs nats-server on PATH");
        };
        let admin = hub.bus("hub-admin").await;
        admin.provision().await.unwrap();
        let authority = hub.bus("controller-bridge").await;

        let (initial, rev0) = authority.inbox_release_get(&controller).await.unwrap();
        assert_eq!((initial, rev0), (InboxRelease::default(), 0));
        assert_eq!(
            authority
                .inbox_release_notice_state(&controller, 0)
                .await
                .unwrap(),
            (false, 0)
        );

        // CAS purge at expected_revision = 0 on an unwritten reserved slot advances the
        // slot revision so a delayed predecessor put at rev 0 fails with Conflict.
        let fenced_slot1 = authority
            .inbox_release_notice_purge(&controller, 1, 0)
            .await
            .unwrap();
        assert!(fenced_slot1 > 0);
        assert_eq!(
            authority
                .inbox_release_notice_state(&controller, 1)
                .await
                .unwrap(),
            (false, fenced_slot1)
        );
        assert!(
            matches!(
                authority
                    .inbox_release_notice_put(&controller, 1, 0, &notice)
                    .await,
                Err(BusError::Conflict { expected: 0, .. })
            ),
            "accounts {accounts}: delayed put at rev 0 must conflict after CAS purge"
        );

        // Notice payload round-trip + CAS slot revision, and CAS index update.
        let put_seq = authority
            .inbox_release_notice_put(&controller, 0, 0, &notice)
            .await
            .unwrap();
        assert_eq!(
            authority
                .inbox_release_notice_state(&controller, 0)
                .await
                .unwrap(),
            (true, put_seq)
        );
        assert_eq!(
            authority
                .inbox_release_notice_get(&controller, 0, &notice_id)
                .await
                .unwrap(),
            (Some(notice.clone()), put_seq),
            "accounts {accounts}: controller-bridge reads back its signed notice"
        );
        let mut rec_live = rec.clone();
        rec_live.notices.get_mut(&notice_id).unwrap().slot_rev = put_seq;
        let rev1 = authority
            .inbox_release_update(&controller, &rec_live, rev0)
            .await
            .unwrap();
        assert_eq!(
            authority.inbox_release_get(&controller).await.unwrap(),
            (rec_live.clone(), rev1),
            "accounts {accounts}: controller-bridge reads back its signed record"
        );

        // Two live bus clients racing on the same revision: second writer advances rev1 ->
        // rev2, and a stale writer submitting expected_revision = rev1 gets Conflict without
        // erasing rev2.
        let authority_b = hub.bus("controller-bridge").await;
        let rev2 = authority_b
            .inbox_release_update(&controller, &rec2, rev1)
            .await
            .unwrap();
        assert!(rev2 > rev1);
        assert!(
            matches!(
                authority
                    .inbox_release_update(&controller, &rec_live, rev1)
                    .await,
                Err(BusError::Conflict { expected, .. }) if expected == rev1
            ),
            "accounts {accounts}: stale CAS write must fail with Conflict"
        );
        assert_eq!(
            authority.inbox_release_get(&controller).await.unwrap(),
            (rec2.clone(), rev2),
            "accounts {accounts}: replacement decision stays intact after stale write conflict"
        );

        // Purging slot 0 via CAS reclaims the 60 KiB payload from KV_HGL_STATE immediately
        // and advances the slot revision so delayed puts or purges from a displaced writer
        // fail with Conflict without clobbering a reused slot.
        let purge_seq = authority
            .inbox_release_notice_purge(&controller, 0, put_seq)
            .await
            .unwrap();
        assert!(purge_seq > put_seq);
        assert_eq!(
            authority
                .inbox_release_notice_state(&controller, 0)
                .await
                .unwrap(),
            (false, purge_seq),
            "accounts {accounts}: purged slot is no longer live and records purge revision"
        );
        assert_eq!(
            authority
                .inbox_release_notice_get(&controller, 0, &notice_id)
                .await
                .unwrap(),
            (None, purge_seq),
            "accounts {accounts}: purged notice is gone"
        );
        let admin_seed = match hub.creds.get("hub-admin").unwrap() {
            Credential::Nkey { seed, .. } => seed.clone(),
            _ => panic!("expected admin NKey"),
        };
        let raw = async_nats::ConnectOptions::new()
            .nkey(admin_seed)
            .connect(&hub.url)
            .await
            .unwrap();
        let js = async_nats::jetstream::new(raw);
        let kv_stream = js
            .get_stream(format!("KV_{}", hgl_ai_proto::KV_STATE))
            .await
            .unwrap();
        assert!(
            kv_stream.get_raw_message(put_seq).await.is_err(),
            "accounts {accounts}: purged 60 KiB notice payload must be reclaimed from KV_HGL_STATE stream (seq {put_seq})"
        );
        // Replacement reuses slot 0 at `purge_seq`; stale put and stale purge both Conflict.
        let reused_seq = authority_b
            .inbox_release_notice_put(&controller, 0, purge_seq, &notice2)
            .await
            .unwrap();
        assert!(reused_seq > purge_seq);
        assert!(
            matches!(
                authority
                    .inbox_release_notice_put(&controller, 0, purge_seq, &notice)
                    .await,
                Err(BusError::Conflict { expected, .. }) if expected == purge_seq
            ),
            "accounts {accounts}: delayed slot put fails with Conflict"
        );
        assert!(
            matches!(
                authority
                    .inbox_release_notice_purge(&controller, 0, put_seq)
                    .await,
                Err(BusError::Conflict { expected, .. }) if expected == put_seq
            ),
            "accounts {accounts}: delayed slot purge fails with Conflict"
        );
        assert_eq!(
            authority_b
                .inbox_release_notice_get(&controller, 0, &notice2_id)
                .await
                .unwrap(),
            (Some(notice2.clone()), reused_seq),
            "accounts {accounts}: reused slot payload stays intact after stale put and purge"
        );

        // The controller-bridge cannot write any other HGL_STATE key.
        assert!(
            authority.state_put("mode", "drain").await.is_err(),
            "accounts {accounts}: controller-bridge cannot write mode"
        );
        assert!(
            authority
                .state_put(&hgl_ai_bus::inbox_held_key(&controller), "{}")
                .await
                .is_err(),
            "accounts {accounts}: controller-bridge cannot write inbox.held"
        );

        let (_, rev) = admin.state_last(&key).await.unwrap();
        for who in [
            "build-1",
            "lab2",
            "lab1-builder",
            "hub-coord",
            "hub-lander",
            "console",
        ] {
            let b = hub.bus(who).await;
            let what = format!("accounts {accounts}: {who}");
            let wrote = [
                b.inbox_release_update(&controller, &forged, rev)
                    .await
                    .is_ok(),
                b.inbox_release_notice_put(&controller, 0, reused_seq, &notice)
                    .await
                    .is_ok(),
                b.inbox_release_notice_purge(&controller, 0, reused_seq)
                    .await
                    .is_ok(),
                b.state_put(&key, "forged").await.is_ok(),
                b.state_put(&notice_key, "forged").await.is_ok(),
                b.state_update(&key, "forged", rev).await.is_ok(),
                b.state_create(&other_key, "forged").await.is_ok(),
                b.state_del(&key).await.is_ok(),
            ];
            assert_eq!(wrote, [false; 8], "{what}");
            let (_, after_rev) = admin.state_last(&key).await.unwrap();
            assert_eq!(after_rev, rev, "{what}: record untouched");
            assert!(
                admin.state_get(&other_key).await.unwrap().is_none(),
                "{what}: other key absent"
            );
            if who != "console" {
                b.state_put("mode", "normal").await.unwrap();
            }
        }
        assert_eq!(
            authority.inbox_release_get(&controller).await.unwrap(),
            (rec2.clone(), rev2),
            "accounts {accounts}: record still intact"
        );

        // Even if a privileged writer plants an unsigned or differently-signed record
        // directly at the key, the controller-bridge refuses to act on it (while still
        // returning the broker revision so it can safely replace it via CAS).
        let forged_rev = admin
            .inbox_release_update(&controller, &forged, rev2)
            .await
            .unwrap();
        assert_eq!(
            authority.inbox_release_get(&controller).await.unwrap(),
            (InboxRelease::default(), forged_rev),
            "accounts {accounts}: wrong-key record ignored"
        );
        let unsigned_rev = admin
            .state_put(
                &key,
                r#"{"seat":"controller","payload":"{\"decisions\":{}}"}"#,
            )
            .await
            .unwrap();
        assert_eq!(
            authority.inbox_release_get(&controller).await.unwrap(),
            (InboxRelease::default(), unsigned_rev),
            "accounts {accounts}: unsigned record ignored"
        );
    }
}

/// hgl-ai#721 (r6): after 20, and after 10,001, landing reports in one interval, the periodic report is
/// out of `status list`'s default page, but tick step 7's lookup still finds it, so the
/// next tick does not post a duplicate.
#[tokio::test]
async fn a_periodic_report_is_found_after_10001_landing_reports() {
    let Some(hub) = Hub::start_layout(false, &[], |_, conf| conf) else {
        return;
    };
    hub.bus("hub-admin").await.provision().await.unwrap();
    let bus = hub.bus("build-1").await;
    let start = chrono::Utc::now() - chrono::Duration::seconds(30);
    let interval = hgl_ai_proto::utc_stamp(start);
    let heading = hgl_ai_proto::runbook::periodic_heading(&interval);
    let controller = seat("controller");
    assert!(
        hgl_ai_owner::periodic_status(&bus, start, &interval)
            .await
            .unwrap()
            .is_none()
    );
    hgl_ai_owner::status_post(&bus, &controller, &format!("{heading}\n## Landed\nnothing"))
        .await
        .unwrap();
    // 10,001 landing reports after it, published pipelined as stored reports (status_post
    // serializes each on the subject, which would take most of a minute).
    let admin = hub.admin_js().await;
    let subject = hgl_ai_owner::event::status_subject();
    for batch in (0..10_001).collect::<Vec<u32>>().chunks(1_000) {
        let mut acks = Vec::new();
        for i in batch {
            let report = hgl_ai_owner::Status {
                v: 1,
                sender: controller.clone(),
                at: hgl_ai_proto::utc_now_stamp(),
                body: format!("## Landed\nhgl-ai#{i}"),
                review_checkpoint: None,
            };
            acks.push(
                admin
                    .publish(subject.clone(), serde_json::to_vec(&report).unwrap().into())
                    .await
                    .unwrap(),
            );
        }
        for a in acks {
            a.await.unwrap();
        }
    }
    let page = hgl_ai_owner::statuses(&bus, start - chrono::Duration::hours(1), 20)
        .await
        .unwrap();
    assert_eq!(page.len(), 20);
    assert!(
        !page
            .iter()
            .any(|(_, s)| hgl_ai_proto::runbook::is_periodic_for(&s.body, &interval)),
        "the default page no longer shows it"
    );
    let found = hgl_ai_owner::periodic_status(&bus, start, &interval)
        .await
        .unwrap()
        .expect("the periodic report");
    assert!(found.1.body.starts_with(&heading));
    // The previous lookup kept only the newest 10,000 reports and missed it here.
    let newest = hgl_ai_owner::statuses(&bus, start - chrono::Duration::hours(1), 10_000)
        .await
        .unwrap();
    assert!(
        !newest
            .iter()
            .any(|(_, s)| hgl_ai_proto::runbook::is_periodic_for(&s.body, &interval))
    );
    // A role that cannot read the reports gets an error, never an absence (r6).
    assert!(
        hgl_ai_owner::periodic_status(&hub.bus("screen").await, start, &interval)
            .await
            .is_err()
    );
    // Another interval's report is not this one's.
    let later = hgl_ai_proto::utc_stamp(start + chrono::Duration::hours(3));
    assert!(
        hgl_ai_owner::periodic_status(&bus, start, &later)
            .await
            .unwrap()
            .is_none()
    );
    // r6: that interval's exact heading in a report another field of which does not decode
    // is a failed read, not an absence that would authorize a duplicate.
    let bad = serde_json::json!({
        "v": 1, "sender": "controller", "at": hgl_ai_proto::utc_now_stamp(),
        "body": hgl_ai_proto::runbook::periodic_heading(&later),
        "review_checkpoint": {"not": "a checkpoint"},
    });
    admin
        .publish(subject.clone(), serde_json::to_vec(&bad).unwrap().into())
        .await
        .unwrap()
        .await
        .unwrap();
    assert!(
        hgl_ai_owner::periodic_status(&bus, start, &later)
            .await
            .is_err()
    );
    // r6: duplicate body fields, the heading first and an ordinary body last, are not a
    // readable report (a generic JSON read keeps only the last); a failed read again.
    let other = hgl_ai_proto::utc_stamp(start + chrono::Duration::hours(6));
    let dup = format!(
        "{{\"v\":1,\"sender\":\"controller\",\"at\":\"{}\",\"body\":\"{}\",\"body\":\"landed\"}}",
        hgl_ai_proto::utc_now_stamp(),
        hgl_ai_proto::runbook::periodic_heading(&other)
    );
    admin
        .publish(subject.clone(), dup.into_bytes().into())
        .await
        .unwrap()
        .await
        .unwrap();
    assert!(
        hgl_ai_owner::periodic_status(&bus, start, &other)
            .await
            .is_err()
    );
}

fn seat(s: &str) -> Seat {
    Seat::new(s).unwrap()
}

/// Refused: the API's permission error, or, where the server drops the lookup itself
/// (a stream the user may not even look up), no answer.
fn refused(r: Result<impl std::fmt::Debug, BusError>) {
    match r {
        Err(BusError::Denied { .. }) => {}
        Err(e) if e.to_string().contains("timed out") => {}
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn denied(r: Result<impl std::fmt::Debug, BusError>) -> String {
    match r {
        Err(e @ BusError::Denied { .. }) => e.to_string(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// `request` as `c`, with a second to answer: `None` when nothing answers (the server
/// drops a request the user may not publish), else the reply's payload.
async fn ask(c: &async_nats::Client, subject: &str, body: serde_json::Value) -> Option<String> {
    match tokio::time::timeout(
        Duration::from_secs(1),
        c.request(subject.to_string(), body.to_string().into()),
    )
    .await
    {
        Ok(Ok(m)) => Some(String::from_utf8_lossy(&m.payload).into_owned()),
        _ => None,
    }
}

/// The payload a pull request on `subject` delivers within a second: `None` when nothing
/// comes. A pulled message carries its stream subject, which `request` does not match, so
/// this subscribes to the reply itself.
async fn pull_once(c: &async_nats::Client, subject: &str) -> Option<String> {
    let reply = c.new_inbox();
    let mut replies = c.subscribe(reply.clone()).await.unwrap();
    let body = serde_json::json!({"batch": 1, "no_wait": true}).to_string();
    c.publish_with_reply(subject.to_string(), reply, body.into())
        .await
        .unwrap();
    c.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), replies.next())
        .await
        .ok()
        .flatten()
        .filter(|m| m.status.is_none())
        .map(|m| String::from_utf8_lossy(&m.payload).into_owned())
}

/// Each request gets no answer (asked all at once).
async fn unanswered(c: &async_nats::Client, asks: Vec<(String, serde_json::Value)>) {
    let answers = futures::future::join_all(
        asks.into_iter()
            .map(|(subject, body)| async move { (ask(c, &subject, body).await, subject) }),
    )
    .await;
    for (answer, subject) in answers {
        assert_eq!(answer, None, "{subject}");
    }
}

/// A consumer create's body: an ordered push consumer, as a watch makes, delivering to
/// `deliver` (`filter`: one subject, `filters`: several, neither: the whole stream).
fn consumer_body(
    stream: &str,
    name: Option<&str>,
    durable: Option<&str>,
    deliver: &str,
    filter: Option<&str>,
    filters: &[&str],
) -> serde_json::Value {
    let mut config = serde_json::json!({
        "deliver_subject": deliver,
        "deliver_policy": "last_per_subject",
        "ack_policy": "none",
        "flow_control": true,
        "idle_heartbeat": 5_000_000_000u64,
    });
    if let Some(n) = name {
        config["name"] = n.into();
    }
    if let Some(d) = durable {
        config["durable_name"] = d.into();
    }
    if let Some(f) = filter {
        config["filter_subject"] = f.into();
    }
    if !filters.is_empty() {
        config["filter_subjects"] = filters.into();
    }
    serde_json::json!({"stream_name": stream, "config": config})
}

/// Subscribe to `deliver`, ask for a consumer delivering there, and read for a second:
/// the API's answer, if any, and the values delivered.
async fn consume(
    c: &async_nats::Client,
    subject: &str,
    body: serde_json::Value,
) -> (Option<String>, Vec<String>) {
    let deliver = body["config"]["deliver_subject"]
        .as_str()
        .unwrap()
        .to_string();
    let mut sub = c.subscribe(deliver).await.unwrap();
    c.flush().await.unwrap();
    let answer = ask(c, subject, body).await;
    let mut got = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(m) = sub.next().await {
            got.push(String::from_utf8_lossy(&m.payload).into_owned());
        }
    })
    .await;
    (answer, got)
}

/// What the hub holds that the viewer may not read: values of `HGL_STATE` outside the
/// page's keys.
const SECRET: &str = "not-for-the-viewer";

/// A client of `who` that reports its refusals.
async fn spy(
    hub: &Hub,
    who: &str,
) -> (
    async_nats::Client,
    tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let c = hub
        .raw_with(
            who,
            async_nats::ConnectOptions::new().event_callback(move |e| {
                let tx = tx.clone();
                async move {
                    let s = e.to_string();
                    if s.to_ascii_lowercase().contains("permissions violation") {
                        let _ = tx.send(s);
                    }
                }
            }),
        )
        .await;
    (c, rx)
}

/// Prove the server refuses every publish in `subjects` on `c`, associating each refusal
/// with its own subject via a trailing known-denied sentinel publish so single-connection
/// FIFO server error ordering determines the outcome without a short timeout or
/// async-nats's 128-event callback queue overflowing (hgl-ai#1971).
async fn refuse_publishes(
    c: &async_nats::Client,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    who: &str,
    subjects: &[String],
) {
    while rx.try_recv().is_ok() {}
    for (batch_idx, batch) in subjects.chunks(16).enumerate() {
        let sentinel = format!("_hgl.probe.deny.{who}.{batch_idx}");
        let sentinel_needle = format!("\"{sentinel}\"");
        for subject in batch {
            c.publish(subject.clone(), "forged".into()).await.unwrap();
        }
        c.publish(sentinel.clone(), "".into()).await.unwrap();
        c.flush().await.unwrap();
        let mut got = Vec::new();
        let mut saw_sentinel = false;
        while let Some(err) = rx.recv().await {
            if err.contains(&sentinel_needle) {
                saw_sentinel = true;
                break;
            }
            got.push(err);
        }
        assert!(
            saw_sentinel,
            "{who}: error stream closed before denial sentinel {sentinel}; got {got:?}"
        );
        for subject in batch {
            assert!(
                got.iter().any(|e| e.contains(&format!("\"{subject}\""))),
                "{who} published {subject}: {got:?}"
            );
        }
    }
}

/// Run an operation expected to be refused by NATS publish permissions on `subject`.
/// Fails immediately if the operation succeeds, fails without a matching permissions
/// violation, or if the server error stream closes (hgl-ai#1971).
async fn expect_denied<T, E: std::fmt::Display>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    subject: &str,
    what: &str,
    fut: impl std::future::Future<Output = Result<T, E>>,
) {
    if expect_ok_or_denied(rx, subject, what, fut).await.is_some() {
        panic!("{what}: expected refusal for {subject}, got Ok");
    }
}

/// Run an operation that either succeeds or is refused by NATS publish permissions on
/// `subject`. Returns `None` ONLY when the server reports the matching permissions
/// violation; panics on any unrelated operation error or closed error channel (hgl-ai#1971).
async fn expect_ok_or_denied<T, E: std::fmt::Display>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    subject: &str,
    what: &str,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Option<T> {
    while rx.try_recv().is_ok() {}
    let needle = format!("\"{subject}\"");
    tokio::pin!(fut);
    loop {
        tokio::select! {
            res = &mut fut => match res {
                Ok(v) => return Some(v),
                Err(e) => {
                    while let Ok(err) = rx.try_recv() {
                        if err.contains(&needle) {
                            return None;
                        }
                    }
                    panic!("{what}: operation failed without a permissions violation for {subject}: {e}");
                }
            },
            ev = rx.recv() => {
                match ev {
                    Some(err) if err.contains(&needle) => return None,
                    Some(_) => {}
                    None => panic!("{what}: error stream closed before permissions violation for {subject}"),
                }
            }
        }
    }
}

/// Up to `n` refusals, within a few seconds.
async fn refusals(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>, n: usize) -> Vec<String> {
    let mut got = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        while got.len() < n {
            match rx.recv().await {
                Some(e) => got.push(e),
                None => break,
            }
        }
    })
    .await;
    got
}

// ---- One account per role (hgl-ai#141) ----------------------------------------------
//
// Raw JetStream requests under the hub's API prefix: `bus` uses it from hgl-ai#144.

use async_nats::jetstream::{self, consumer};
use hgl_ai_install::users::{Target, access_table, local_subject};

/// The user of each role with an account.
const ROLE_USERS: [(Role, &str); 15] = [
    (Role::Seat, "build-1"),
    (Role::Coord, "hub-coord"),
    (Role::Builder, "lab1-builder"),
    (Role::Console, "console"),
    (Role::Slack, "hub-slack"),
    (Role::Screen, "screen"),
    (Role::ScreenRules, "screen-rules"),
    (Role::PrecheckRules, "precheck-rules"),
    (Role::Precheck, "precheck"),
    (Role::Lander, "hub-lander"),
    (Role::Controller, "hub-controller"),
    (Role::ControllerBridge, "controller-bridge"),
    (Role::Scheduler, "scheduler"),
    (Role::ForgeBackup, "forge-backup"),
    (Role::ForgeAdaptor, "forge-adaptor"),
];

/// A NATS subject pattern matches `subject`.
fn matches(pattern: &str, subject: &str) -> bool {
    let (p, s): (Vec<&str>, Vec<&str>) =
        (pattern.split('.').collect(), subject.split('.').collect());
    for (i, t) in p.iter().enumerate() {
        match *t {
            ">" => return s.len() > i,
            "*" if i < s.len() => {}
            t if i < s.len() && s[i] == t => {}
            _ => return false,
        }
    }
    p.len() == s.len()
}

/// `pattern` with each wildcard token `token`.
fn sample(pattern: &str, token: &str) -> String {
    pattern
        .split('.')
        .map(|t| if t == "*" || t == ">" { token } else { t })
        .collect::<Vec<_>>()
        .join(".")
}

/// The subject a write row publishes on in `HUB`.
fn write_pattern(t: &Target) -> Option<String> {
    match t {
        Target::Keys { bucket, keys } | Target::DirectKeys { bucket, keys } => {
            Some(format!("$KV.{bucket}.{keys}"))
        }
        Target::Subjects(s) => Some(s.clone()),
        // No role writes the canary.
        Target::Canary(bucket) => Some(format!("$KV.{bucket}.>")),
        _ => None,
    }
}

/// What `role` may write, as `HUB` subject patterns.
fn writes_of(role: Role) -> Vec<String> {
    access_table()
        .iter()
        .filter(|r| r.of(role).writes())
        .filter_map(|r| write_pattern(&r.target))
        .collect()
}

impl Hub {
    /// `who`'s JetStream context in its own account, through the hub's API prefix.
    async fn js_of(&self, who: &str) -> (async_nats::Client, jetstream::Context) {
        let c = self.raw(who).await;
        let js = jetstream::with_prefix(c.clone(), hgl_ai_proto::HUB_API_PREFIX);
        (c, js)
    }

    /// The admin's own raw client and JetStream, in `HUB`.
    async fn admin_raw_js(&self) -> (async_nats::Client, jetstream::Context) {
        let Credential::Nkey { seed, .. } = self.creds["hub-admin"].clone() else {
            unreachable!()
        };
        let c = async_nats::ConnectOptions::with_nkey(seed)
            .custom_inbox_prefix(self.inbox("hub-admin"))
            .connect(&self.url)
            .await
            .unwrap();
        let js = jetstream::new(c.clone());
        (c, js)
    }

    /// The admin's own JetStream, in `HUB`.
    async fn admin_js(&self) -> jetstream::Context {
        self.admin_raw_js().await.1
    }
}

/// The hub provisioned, with the verdict bucket (hgl-ai#145), two keys in every bucket,
/// two messages in every stream, and the Slack adapter's link and delivery keys.
async fn seeded(hub: &Hub) -> jetstream::Context {
    hub.ensure_jetstream_ready().await;
    hub.bus("hub-admin").await.provision().await.unwrap();
    let js = hub.admin_js().await;
    let buckets: std::collections::BTreeSet<String> = access_table()
        .into_iter()
        .filter_map(|r| match r.target {
            Target::Keys { bucket, .. }
            | Target::DirectKeys { bucket, .. }
            | Target::Canary(bucket)
                if bucket != hgl_ai_proto::KV_PRECHECK_RUNS
                    && bucket != hgl_ai_proto::KV_PRECHECK_REQUESTS =>
            {
                Some(bucket)
            }
            _ => None,
        })
        .collect();
    for bucket in buckets {
        {
            let store = js.get_key_value(&bucket).await.unwrap();
            for k in [
                "seed",
                "seed.a",
                "seed.b",
                "links.a.b",
                "d.a.b.c",
                "authors.seed",
                hgl_ai_proto::capacity::KEY,
                hgl_ai_proto::KEY_COORD_OPERATOR,
                hgl_ai_proto::KEY_COORD_TASK_HEADS,
                "idle-intake.seed",
                "idle-intake-ack.seed",
                "controller.runbook",
                "controller.runbook.r1",
                "forge.findings.seed",
                "inbox.release.seed",
                "schedule.seed",
                "sequence.seed",
                hgl_ai_proto::usage_dispatch::KEY,
                "st.seed",
                "hb",
                hgl_ai_bus::timers::TIMER_GENERATOR_LEASE,
            ] {
                store.put(k, "seed".into()).await.unwrap();
            }
        }
    }
    let precheck = js.get_key_value(hgl_ai_proto::KV_PRECHECK).await.unwrap();
    precheck.put("rules", "seed".into()).await.unwrap();
    precheck.put("counter.seed", "seed".into()).await.unwrap();
    let screen = js.get_key_value(KV_SCREEN).await.unwrap();
    screen.put("rule.seed", "seed".into()).await.unwrap();
    screen.put("log.seed", "seed".into()).await.unwrap();
    screen.put("intake.seed", "seed".into()).await.unwrap();
    for s in [
        "hgl.notes.seed",
        "hgl.notes.screen",
        "hgl.owner.thread.seed",
        "hgl.usage.seed",
        "hgl.routing.event.alpha.7",
        "hgl.turns.record.seed",
        "hgl.events.seed",
        "hgl.events.tick",
    ] {
        for _ in 0..2 {
            js.publish(s, "seed".into()).await.unwrap().await.unwrap();
        }
    }
    js
}

/// Whether anything is stored on `subject` in `HUB`; every subject a role could write is
/// in some stream. Absent only when the stream answers "no message found": any other
/// error fails the test, so a denial proof cannot pass on a failed read.
async fn stored(admin: &jetstream::Context, subject: &str) -> bool {
    last_stored_sequence(admin, subject).await.is_some()
}

async fn last_stored_sequence(admin: &jetstream::Context, subject: &str) -> Option<u64> {
    use async_nats::jetstream::stream::LastRawMessageErrorKind;
    let name = admin
        .stream_by_subject(subject)
        .await
        .unwrap_or_else(|e| panic!("no stream holds {subject}: {e}"));
    let stream = admin.get_stream(&name).await.unwrap();
    match stream.get_last_raw_message_by_subject(subject).await {
        Ok(message) => Some(message.sequence),
        Err(e) if e.kind() == LastRawMessageErrorKind::NoMessageFound => None,
        Err(e) => panic!("reading {subject} back from {name}: {e}"),
    }
}

/// Up to `n` messages of one pull, within two seconds.
async fn pull(c: &consumer::Consumer<consumer::pull::Config>, n: usize) -> Vec<jetstream::Message> {
    let mut b = c
        .batch()
        .max_messages(n)
        .expires(Duration::from_secs(2))
        .messages()
        .await
        .unwrap();
    let mut out = Vec::new();
    while let Some(m) = b.next().await {
        out.push(m.unwrap());
    }
    out
}

fn role_writes_locks(role: Role) -> bool {
    writes_of(role).iter().any(|w| w == "$KV.HGL_LOCKS.>")
}

/// Write a fixture credential as a host keeps one: mode 0600 from creation.
fn write_private(path: &std::path::Path, text: &str) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

impl Hub {
    /// A host's configuration with `who`'s credential as its `hub.token`.
    fn host_cfg(&self, who: &str) -> hgl_ai_config::Config {
        self.host_cfg_as(who, false)
    }

    /// [`Hub::host_cfg`], the credential a bare seed when `bare`: no role named.
    fn host_cfg_as(&self, who: &str, bare: bool) -> hgl_ai_config::Config {
        let Credential::Nkey {
            seed, user, role, ..
        } = self.creds[who].clone()
        else {
            unreachable!()
        };
        let dir = self.conf.with_file_name(format!("host-{who}-{bare}"));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("hub.token");
        if !f.exists() {
            let text = if bare {
                seed
            } else {
                Credential::render_nkey(&user.unwrap(), &role.unwrap(), &seed)
            };
            write_private(&f, &text);
        }
        let mut cfg = hgl_ai_config::Config::new("t");
        cfg.hub.url = self.url.clone();
        cfg.hub.token_file = f.display().to_string();
        cfg
    }

    /// `who`'s fixture credential, supplied to a check explicitly: a caller's
    /// `HGL_AI_HUB_CREDENTIAL` cannot select another (hgl-ai#739). `bare` drops the
    /// user and role lines, as [`Hub::host_cfg_as`] does.
    fn cred(&self, who: &str, bare: bool) -> Credential {
        let Credential::Nkey {
            seed,
            user,
            role,
            seat,
        } = self.creds[who].clone()
        else {
            unreachable!()
        };
        if bare {
            Credential::Nkey {
                seed,
                user: None,
                role: None,
                seat: None,
            }
        } else {
            Credential::Nkey {
                seed,
                user,
                role,
                seat,
            }
        }
    }
}

/// A hub whose configuration admits anonymous clients admits every key, the probe's
/// included: the probe proves nothing there and must say so (hgl-ai#407, r5).
///
/// Bound to loopback, not nats-server's default wildcard (hgl-ai#516): the ports file
/// names the endpoint the child actually serves, so the first connection cannot race
/// a wildcard address the IPv4 listener does not answer (hgl-ai#897).
#[tokio::test]
async fn a_hub_that_admits_anyone_does_not_pass_the_probe() {
    let Some(hub) = HubOptions::conf("host: \"127.0.0.1\"\nport: -1\n")
        .require(cfg!(feature = "integration-tests"))
        .try_start()
    else {
        return;
    };
    let any = nkeys::KeyPair::new_user().seed().unwrap();
    async_nats::ConnectOptions::with_nkey(any.clone())
        .connect(hub.url())
        .await
        .expect("this endpoint admits any key");
    assert!(!hgl_ai_install::sys::probe_hub(
        hub.url(),
        &any,
        Duration::from_secs(2)
    ));
}

/// A listener that accepts the connection and never greets: the probe's deadline bounds
/// the whole check, handshake included.
#[test]
fn a_silent_listener_cannot_hold_the_probe_past_its_deadline() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("nats://{}", listener.local_addr().unwrap());
    let held = std::thread::spawn(move || {
        let mut open = Vec::new();
        for c in listener.incoming().take(64) {
            open.push(c);
        }
    });
    let seed = nkeys::KeyPair::new_user().seed().unwrap();
    let t0 = Instant::now();
    assert!(!hgl_ai_install::sys::probe_hub(
        &url,
        &seed,
        Duration::from_secs(1)
    ));
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    drop(held);
}

#[path = "users_live/accounts.rs"]
mod accounts;
#[path = "users_live/builder_role.rs"]
mod builder_role;
#[path = "users_live/host.rs"]
mod host;
#[path = "users_live/inboxes.rs"]
mod inboxes;
#[path = "users_live/roles.rs"]
mod roles;
#[path = "users_live/screen.rs"]
mod screen;
#[path = "users_live/viewer.rs"]
mod viewer;

#[path = "users_live/precheck.rs"]
mod precheck;
