use super::*;
use hgl_ai_config::{Config, Forge, ForgeProfile, ForgeRepository, ForgeWebhook};
use hgl_ai_install::nats::{Auth, render_conf};
use hgl_ai_install::users::{Registry, Role};
use hgl_ai_proto::{Event, EventKind, Kind, Note, STREAM_EVENTS};
use hgl_ai_test_hub::HubOptions;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::forge::forgejo::adaptor::Receiver;

const SECRET: &str = "fixture signing key";
const WATCHDOG: Duration = Duration::from_secs(90);

fn config(web: &str, api: &str, secret_file: &Path, token_file: &Path) -> Config {
    let mut cfg = Config::new("fixture");
    cfg.github.repos = vec!["alpha".into()];
    cfg.github
        .profile_tokens
        .insert("local".into(), token_file.display().to_string());
    let mut forge = Forge {
        default_profile: Some("local".into()),
        ..Forge::default()
    };
    forge.profiles.insert(
        "local".into(),
        ForgeProfile {
            provider: ForgeProvider::Forgejo,
            owner: "fleet".into(),
            web_base: web.into(),
            api_base: api.into(),
            clone_url: format!("{web}/{{owner}}/{{repo}}.git"),
        },
    );
    forge.webhooks.insert(
        "adaptor".into(),
        ForgeWebhook {
            url: "http://127.0.0.1:0/merges".into(),
            events: vec!["pull_request".into()],
            secret_file: secret_file.display().to_string(),
        },
    );
    for repo in ["alpha", "disabled"] {
        forge.repositories.insert(
            repo.into(),
            ForgeRepository {
                adopt: true,
                webhooks: vec!["adaptor".into()],
                ..ForgeRepository::default()
            },
        );
    }
    cfg.forge = Some(forge);
    cfg.validate().unwrap();
    cfg
}

async fn wait_for<T>(condition: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    tokio::time::timeout(WATCHDOG, async {
        loop {
            if let Some(value) = check().await {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {condition}"))
}

fn issue(registry: &mut Registry, name: &str, role: Role) -> hgl_ai_bus::Credential {
    let text = registry.issue(name, role, false).unwrap();
    hgl_ai_bus::parse_credential(&text).unwrap().unwrap()
}

fn sign(body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

async fn post(
    http: &reqwest::Client,
    url: &str,
    event: &str,
    delivery: &str,
    body: &str,
    signature: Option<&str>,
) -> u16 {
    let mut req = http
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-Forgejo-Event", event)
        .header("X-Forgejo-Delivery", delivery)
        .body(body.to_owned());
    if let Some(signature) = signature {
        req = req.header("X-Forgejo-Signature", signature);
    }
    let response = req.send().await.unwrap();
    let status = response.status().as_u16();
    assert!(response.bytes().await.unwrap().is_empty());
    status
}

#[tokio::test]
async fn live_signed_merge_deliveries_share_the_lander_fact() {
    let Some(bin) = forgejo_bin() else {
        eprintln!("skipped: no forgejo binary (PATH or HGL_FORGEJO_BIN)");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (_forge, api, web, token) = start(&bin, dir.path());
    let secret_file = write_secret_file(dir.path(), "webhook.secret", SECRET);
    let token_file = write_secret_file(dir.path(), "forge.token", &token);
    let cfg = config(&web, &api, &secret_file, &token_file);

    let mut registry = Registry::default();
    let admin_cred = issue(&mut registry, "fixture-admin", Role::Admin);
    let adaptor_cred = issue(&mut registry, "forge-adaptor", Role::ForgeAdaptor);
    let lander_cred = issue(&mut registry, "fixture-lander", Role::Lander);
    let store = dir.path().join("jetstream");
    std::fs::create_dir(&store).unwrap();
    let hub =
        HubOptions::conf(render_conf("127.0.0.1", 0, &store, &Auth::Users(&registry))).start();
    let admin = Bus::connect_with(hub.url(), Some(admin_cred.clone()))
        .await
        .unwrap();
    assert!(Receiver::bind(&cfg, "adaptor", admin).await.is_err());
    let admin = Bus::connect_with(hub.url(), Some(admin_cred.clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let mut push_only = cfg.clone();
    push_only
        .forge
        .as_mut()
        .unwrap()
        .webhooks
        .get_mut("adaptor")
        .unwrap()
        .events = vec!["push".into()];
    push_only.validate().unwrap();
    let ingress = Bus::connect_with(hub.url(), Some(adaptor_cred.clone()))
        .await
        .unwrap();
    let Err(error) = Receiver::bind(&push_only, "adaptor", ingress).await else {
        panic!("a push-only subscription started a merge receiver");
    };
    assert_eq!(
        error.to_string(),
        "the selected Forgejo webhook must subscribe to pull_request"
    );
    let ingress = Bus::connect_with(hub.url(), Some(adaptor_cred))
        .await
        .unwrap();
    let receiver = Receiver::bind(&cfg, "adaptor", ingress).await.unwrap();
    let addr = receiver.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    let url = format!("http://{addr}/merges");
    let stats = receiver.stats();
    let (stop, done) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(receiver.serve(async {
        let _ = done.await;
    }));

    let http = Http::new().unwrap();
    let r = "repos/fleet/alpha";
    call(
        &http,
        &api,
        &token,
        Method::Post,
        "user/repos",
        json!({
            "name": "alpha", "private": true, "auto_init": true, "default_branch": "main",
        }),
    )
    .await;
    call(
        &http,
        &api,
        &token,
        Method::Post,
        &format!("{r}/hooks"),
        json!({
            "type": "forgejo", "active": true, "events": ["pull_request"],
            "config": {"url": url, "content_type": "json", "secret": SECRET},
        }),
    )
    .await;
    call(
        &http,
        &api,
        &token,
        Method::Post,
        &format!("{r}/contents"),
        json!({
            "branch": "main", "new_branch": "feature", "message": "add change",
            "files": [file("change.txt", "change\n")],
        }),
    )
    .await;
    let pr = call(
        &http,
        &api,
        &token,
        Method::Post,
        &format!("{r}/pulls"),
        json!({
            "head": "feature", "base": "main", "title": "test merge",
        }),
    )
    .await;
    let number = pr["number"].as_u64().unwrap();
    let head = pr["head"]["sha"].as_str().unwrap();
    let pr_path = format!("{r}/pulls/{number}");
    wait_for("Forgejo to mark the pull request mergeable", async || {
        (get(&http, &api, &token, &pr_path).await["mergeable"] == true).then_some(())
    })
    .await;
    call(
        &http,
        &api,
        &token,
        Method::Post,
        &format!("{pr_path}/merge"),
        json!({
            "Do": "merge", "head_commit_id": head,
        }),
    )
    .await;
    let merged_pr = get(&http, &api, &token, &pr_path).await;
    let merge = merged_pr["merge_commit_sha"].as_str().unwrap();
    assert_ne!(merge, head);

    let subject = EventKind::Merged.subject();
    let message = wait_for("the signed merge in JetStream", async || {
        assert_eq!(stats.rejected(), 0, "Forgejo's delivery was rejected");
        admin.event_next(&subject, 0).await.unwrap()
    })
    .await;
    let event: Event = serde_json::from_slice(&message.payload).unwrap();
    event.check().unwrap();
    assert_eq!(event.by, "forge-adaptor");
    assert_eq!(event.repo.as_deref(), Some("alpha"));
    assert_eq!(event.pr, Some(number));
    assert_eq!(event.commit.as_deref(), Some(head));
    assert_eq!(event.merge.as_ref().unwrap().merge_commit, merge);
    assert_eq!(event.merge.as_ref().unwrap().resulting_main, merge);
    assert_eq!(stats.rejected(), 0);

    call(
        &http,
        &api,
        &token,
        Method::Post,
        &format!("{r}/contents"),
        json!({
            "branch": "main", "message": "advance main",
            "files": [file("later.txt", "later\n")],
        }),
    )
    .await;
    let replay = json!({
        "action": "closed", "repository": {"full_name": "fleet/alpha"}, "number": number,
        "pull_request": get(&http, &api, &token, &pr_path).await,
    });
    assert_ne!(replay["pull_request"]["base"]["sha"], merge);
    let body = replay.to_string();
    let signature = sign(&body);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WATCHDOG)
        .build()
        .unwrap();
    for id in ["first-replay", "first-replay", "second-replay"] {
        assert_eq!(
            post(&client, &url, "pull_request", id, &body, Some(&signature)).await,
            204
        );
    }

    let mut landed = Note::new(
        Seat::new("controller").unwrap(),
        Seat::broadcast(),
        Kind::Landed,
        "landed",
    );
    landed.created_at = event.at.clone();
    landed.repo = Some("alpha".into());
    landed.issue = 42;
    landed.pr = Some(number);
    landed.head = Some(head.into());
    landed.base = Some(merge.into());
    let e2 = Event::for_note(&landed).unwrap();
    assert_eq!(event.id, e2.id);
    assert_eq!(event.merge, e2.merge);
    let lander = Bus::connect_with(hub.url(), Some(lander_cred))
        .await
        .unwrap();
    let receipt = lander.publish_hub_event(&e2).await.unwrap();
    assert!(receipt.duplicate);
    assert_eq!(receipt.seq, message.seq);

    for signature in [None, Some("00".repeat(32)).as_deref()] {
        assert_eq!(
            post(&client, &url, "pull_request", "rejected", &body, signature).await,
            401
        );
    }
    assert_eq!(stats.rejected(), 2);

    let mut foreign = replay.clone();
    foreign["repository"]["full_name"] = json!("other/alpha");
    let mut disabled = replay.clone();
    disabled["repository"]["full_name"] = json!("fleet/disabled");
    let mut ordinary_close = replay;
    ordinary_close["pull_request"]["merged"] = json!(false);
    for ignored in [foreign, disabled, ordinary_close] {
        let ignored = ignored.to_string();
        assert_eq!(
            post(
                &client,
                &url,
                "pull_request",
                "ignored",
                &ignored,
                Some(&sign(&ignored))
            )
            .await,
            204
        );
    }
    assert!(
        admin
            .event_next(&subject, message.seq)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(stats.rejected(), 2);

    let seed = admin_cred.nkey_keypair().unwrap().unwrap().seed().unwrap();
    let raw_admin = async_nats::ConnectOptions::with_nkey(seed)
        .connect(hub.url())
        .await
        .unwrap();
    async_nats::jetstream::new(raw_admin)
        .delete_stream(STREAM_EVENTS)
        .await
        .unwrap();
    // Without the stream, a publish attempt fails even for the already observed merge.
    assert_eq!(
        post(&client, &url, "push", "push", &body, Some(&signature)).await,
        204
    );
    assert_eq!(
        post(
            &client,
            &url,
            "pull_request",
            "no-ack",
            &body,
            Some(&signature)
        )
        .await,
        503
    );
    assert_eq!(stats.rejected(), 3);
    stop.send(()).unwrap();
    tokio::time::timeout(WATCHDOG, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
