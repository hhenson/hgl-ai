//! Hub users against a real `nats-server` from `PATH` (skipped without one), started with
//! the rendered `nats.conf`: each role's permissions hold, and no seat can make a note or
//! thread event that a seat's inbox or the console accepts as the owner's (OWN-5).

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use futures::StreamExt;
use hgl_ai_bus::{Bus, BusError, Credential};
use hgl_ai_install::nats::{Auth, Websocket, render_conf_ws};
use hgl_ai_install::users::{Registry, Role};
use hgl_ai_proto::{KV_SCREEN, Kind, MetricsSample, Note, Seat};

struct Server(Child, #[allow(dead_code)] tempfile::TempDir);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The conf line that has nats-server write its ports file into `dir`.
fn ports_file_dir(dir: &std::path::Path) -> String {
    format!("ports_file_dir: {:?}\n", dir.display().to_string())
}

struct Hub {
    _server: Server,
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
        let bin = std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join("nats-server"))
            .find(|p| p.is_file());
        let Some(bin) = bin else {
            eprintln!("skipped: nats-server is not on PATH");
            return None;
        };
        let d = tempfile::tempdir().unwrap();
        let mut reg = Registry::default();
        let mut creds = std::collections::BTreeMap::new();
        for (name, role) in [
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
        ] {
            let text = reg.issue(name, role, false).unwrap();
            creds.insert(name, hgl_ai_bus::parse_credential(&text).unwrap().unwrap());
        }
        for name in omit {
            assert!(reg.remove(name), "{name}");
        }
        // -1 asks nats-server to bind an ephemeral port itself.
        let mut ws = Websocket {
            port: 0,
            origins: vec!["http://localhost".into()],
        };
        let conf = d.path().join("nats.conf");
        std::fs::create_dir_all(d.path().join("store")).unwrap();
        std::fs::write(
            &conf,
            edit(
                &reg,
                render_conf_ws(
                    "127.0.0.1",
                    0,
                    &d.path().join("store"),
                    &Hub::auth(accounts, &reg),
                    Some(&ws),
                ),
            )
            .replace("port: 0\n", "port: -1\n")
                // In the file, not on argv: the hub's argv is exactly `-c CONF`.
                + &ports_file_dir(d.path()),
        )
        .unwrap();
        let stderr_path = d.path().join("stderr.log");
        let stderr = std::fs::File::create(&stderr_path).unwrap();
        let child = Command::new(&bin)
            .arg("-c")
            .arg(&conf)
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .unwrap();
        let store = d.path().join("store");
        let conf_path = conf.clone();
        let ports_dir = d.path().to_path_buf();
        let mut server = Server(child, d);
        let ports_path = server
            .1
            .path()
            .join(format!("nats-server_{}.ports", server.0.id()));
        let deadline = Instant::now() + Duration::from_secs(10);
        let ports = loop {
            let status = server.0.try_wait().expect("check nats-server status");
            if status.is_some() || Instant::now() >= deadline {
                if status.is_none() {
                    let _ = server.0.kill();
                }
                let status =
                    status.unwrap_or_else(|| server.0.wait().expect("wait for nats-server"));
                let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
                panic!(
                    "nats-server startup failed (status: {status}; timeout: {}):\n{stderr}",
                    Instant::now() >= deadline
                );
            }
            if let Ok(contents) = std::fs::read(&ports_path)
                && let Ok(ports) = serde_json::from_slice::<serde_json::Value>(&contents)
            {
                break ports;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let port_from = |key: &str| -> u16 {
            ports[key][0]
                .as_str()
                .expect("listener URL")
                .rsplit_once(':')
                .expect("listener port")
                .1
                .parse()
                .expect("valid listener port")
        };
        let port = port_from("nats");
        ws.port = port_from("websocket");
        Some(Hub {
            _server: server,
            url: format!("nats://127.0.0.1:{port}"),
            creds,
            reg: std::sync::Mutex::new(reg),
            conf: conf_path,
            store,
            ports_dir: ports_dir.clone(),
            port,
            accounts,
            ws,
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
        let env =
            hgl_ai_install::Env::from_process(self.conf.with_file_name("config.toml")).unwrap();
        let sys = hgl_ai_install::RealSystem::new(env);
        assert!(hgl_ai_install::service::reload_hub(&sys, &self.conf, &self.store).unwrap());
    }

    async fn bus(&self, who: &str) -> Bus {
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
    /// `hub.token`, subscribe to `_INBOX.>`?
    async fn shared_inbox(&self, who: &str, bare: bool) -> Option<bool> {
        use hgl_ai_install::Hub as _;
        let Credential::Nkey { seed, user, role } = self.creds[who].clone() else {
            unreachable!()
        };
        let text = if bare {
            seed
        } else {
            Credential::render_nkey(&user.unwrap(), &role.unwrap(), &seed)
        };
        let dir = self.conf.with_file_name(format!("probe-{who}-{bare}"));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("hub.token");
        std::fs::write(&f, text).unwrap();
        let mut cfg = hgl_ai_config::Config::new("t");
        cfg.hub.url = self.url.clone();
        cfg.hub.token_file = f.display().to_string();
        hgl_ai_install::BusHub.shared_inbox(&cfg).await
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
const ROLE_USERS: [(Role, &str); 10] = [
    (Role::Seat, "build-1"),
    (Role::Coord, "hub-coord"),
    (Role::Builder, "lab1-builder"),
    (Role::Console, "console"),
    (Role::Slack, "hub-slack"),
    (Role::Screen, "screen"),
    (Role::ScreenRules, "screen-rules"),
    (Role::PrecheckRules, "precheck-rules"),
    (Role::Precheck, "precheck"),
    (Role::ControllerBridge, "controller-bridge"),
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
        Target::Keys { bucket, keys } => Some(format!("$KV.{bucket}.{keys}")),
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

    /// The admin's own JetStream, in `HUB`.
    async fn admin_js(&self) -> jetstream::Context {
        let Credential::Nkey { seed, .. } = self.creds["hub-admin"].clone() else {
            unreachable!()
        };
        let c = async_nats::ConnectOptions::with_nkey(seed)
            .custom_inbox_prefix(self.inbox("hub-admin"))
            .connect(&self.url)
            .await
            .unwrap();
        jetstream::new(c)
    }
}

/// The hub provisioned, with the verdict bucket (hgl-ai#145), two keys in every bucket,
/// two messages in every stream, and the Slack adapter's link and delivery keys.
async fn seeded(hub: &Hub) -> jetstream::Context {
    hub.bus("hub-admin").await.provision().await.unwrap();
    let js = hub.admin_js().await;
    let buckets: std::collections::BTreeSet<String> = access_table()
        .into_iter()
        .filter_map(|r| match r.target {
            Target::Keys { bucket, .. } | Target::Canary(bucket)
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
                "seed.a",
                "seed.b",
                "links.a.b",
                "d.a.b.c",
                "authors.seed",
                "controller.runbook",
                "controller.runbook.r1",
                "forge.findings.seed",
                "inbox.release.seed",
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
    use async_nats::jetstream::stream::LastRawMessageErrorKind;
    let name = admin
        .stream_by_subject(subject)
        .await
        .unwrap_or_else(|e| panic!("no stream holds {subject}: {e}"));
    let stream = admin.get_stream(&name).await.unwrap();
    match stream.get_last_raw_message_by_subject(subject).await {
        Ok(_) => true,
        Err(e) if e.kind() == LastRawMessageErrorKind::NoMessageFound => false,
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
        let Credential::Nkey { seed, user, role } = self.creds[who].clone() else {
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
}

/// A hub whose configuration admits anonymous clients admits every key, the probe's
/// included: the probe proves nothing there and must say so (hgl-ai#407, r5).
#[tokio::test]
async fn a_hub_that_admits_anyone_does_not_pass_the_probe() {
    let Some(bin) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("nats-server"))
        .find(|p| p.is_file())
    else {
        eprintln!("skipped: nats-server is not on PATH");
        return;
    };
    let d = tempfile::tempdir().unwrap();
    let conf = d.path().join("open.conf");
    std::fs::write(&conf, format!("port: -1\n{}", ports_file_dir(d.path()))).unwrap();
    let child = Command::new(&bin)
        .arg("-c")
        .arg(&conf)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ports = d.path().join(format!("nats-server_{}.ports", child.id()));
    let _server = Server(child, d);
    let deadline = Instant::now() + Duration::from_secs(10);
    let url = loop {
        if let Ok(text) = std::fs::read(&ports)
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&text)
        {
            break v["nats"][0].as_str().unwrap().to_string();
        }
        assert!(Instant::now() < deadline, "nats-server did not start");
        std::thread::sleep(Duration::from_millis(50));
    };
    let any = nkeys::KeyPair::new_user().seed().unwrap();
    async_nats::ConnectOptions::with_nkey(any.clone())
        .connect(&url)
        .await
        .expect("this endpoint admits any key");
    assert!(!hgl_ai_install::sys::probe_hub(
        &url,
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
