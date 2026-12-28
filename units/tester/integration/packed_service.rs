//! A replacement on the same root. The builder serves a pack over the
//! local kit hub. No checkout, credentials, or externally running services.
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{StreamExt, channel::mpsc};
use hgl_ai_kit::{Answer, Draft, Hub, Reply, State, hub::memory::MemoryHub};
use hgl_ai_tester::{cli::serve_lane, lane::Lane, lock::FileLock};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

const HOST: &str = "test-a";
const TESTS: &str = "artifacts/pack/tests.toml";
const FILE: &str = "artifacts/pack/tests/value.ps1";
const RECIPE: &str = r#"
repo = "demo"
unit = "sample"
[[step]]
name = "read"
memcap_gb = 1
run.windows = '''
if (Test-Path .git) { exit 2 }
if ((& ./tests/value.ps1) -ne 'packed') { exit 3 }
$file = Get-Item ./tests/value.ps1
$time = $file.LastWriteTimeUtc
[IO.File]::WriteAllText($file.FullName, "Write-Output 'edited'")
$file.LastWriteTimeUtc = $time
Set-Content ./proof.txt 'from read'
'''
[[step]]
name = "check"
needs = ["step:read"]
run.windows = '''
if ((Get-Content ./proof.txt) -ne 'from read') { exit 4 }
if ((& ./tests/value.ps1) -ne 'edited') { exit 5 }
Write-Output 'pack passed'
'''
"#;

async fn ask(h: &dyn Hub, kind: &str, body: Value) -> Value {
    let draft = Draft::new(format!("req.tester.{kind}"), body).host(HOST);
    let until = h.clock().now() + chrono::Duration::minutes(1);
    let Answer::Reply(m) = h.request(draft, until).await.unwrap() else {
        panic!("no reply")
    };
    let reply = Reply::of(&m.body).unwrap().1;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    reply.value.unwrap()
}

async fn exercise(root: &Path, valid: bool) {
    hgl_ai_tester::Recipe::parse(RECIPE).unwrap();
    let (memory, _) = MemoryHub::scripted();
    for text in [
        include_str!("../../../contracts/common/hub.toml"),
        include_str!("../../../contracts/builder/hub.toml"),
        include_str!("../../../contracts/tester/hub.toml"),
    ] {
        memory.rights(&toml::from_str(text).unwrap());
    }
    let operator = memory.connect("operator");
    let builder = memory.connect("builder.test-b");
    let tester = Arc::new(memory.connect("tester.test-a"));
    let cfg = serde_json::from_value(json!({"host":HOST,"root":root})).unwrap();
    let lead = FileLock::lock(&root.join("tester.lock")).unwrap();
    let (stop, stops) = mpsc::unbounded();
    let server = serve_lane(tester, cfg, stops, |cfg| {
        let lane = Lane::new(cfg)?;
        #[cfg(windows)]
        let lane = {
            let mut lane = lane;
            lane.launcher
                .installed(Path::new(env!("CARGO_BIN_EXE_hgl-ai-tester")))?;
            lane
        };
        Ok(lane)
    });
    let run = async {
        memory
            .until(|h| h.stored().iter().any(|s| s.subject == "evt.tester.up"))
            .await;
        let health = ask(&operator, "health", json!({})).await;
        assert!(health.to_string().contains("standby"), "{health}");
        drop(lead);
        let mut requests = builder.requests("builder").await.unwrap();
        let recipe = std::env::var("TESTER_DESCENDANT_READY").map_or_else(
            |_| RECIPE.to_owned(),
            |event| {
                RECIPE.replace(
                    "if (Test-Path .git)",
                    &format!(
                        r#"
$ready = [Threading.EventWaitHandle]::OpenExisting('{event}')
$null = $ready.Set()
$null = (New-Object Threading.ManualResetEvent($false)).WaitOne()
if (Test-Path .git)"#
                    ),
                )
            },
        );
        let serve = tokio::spawn(async move {
            while let Some(request) = requests.next().await {
                let delivery = request.unwrap();
                let m = delivery.message.as_ref().unwrap();
                let data = match m.body["step"].as_str().unwrap() {
                    TESTS => recipe.as_str(),
                    FILE => "Write-Output 'packed'",
                    path => panic!("unexpected read: {path}"),
                };
                let reply = Reply::value(
                    json!({"size":data.len(),"mode":0o644,"data":STANDARD.encode(data)}),
                );
                builder.answer(m, reply.body(&m.env.id)).await.unwrap();
                delivery.ack().await.unwrap();
            }
        });
        let builder = memory.connect("builder.test-b");
        let id = "20261218-171920-5d1a08";
        let head = "a".repeat(40);
        let paths = if valid {
            json!([TESTS, FILE])
        } else {
            json!(["artifacts/../outside"])
        };
        let mut row = json!({"v":1,"id":id,"repo":"demo","head":head,"base_sha":head,"version":head,
            "host":"test-b","platform":std::env::consts::OS,"arch":std::env::consts::ARCH,
            "executor":"local","status":"pass","started_at":"20261218T171920Z","log_dir":"",
            "steps":[{"name":"pack","status":"pass","artifacts":paths}],
            "purpose":"artifact","unit":"sample","recipe_rev":1,"test":{"release":true}});
        let event = Draft::new("evt.builder.built", row.clone())
            .v(2)
            .id(format!("built-{id}"));
        row["asked"] = json!({"event":{"kind":"evt.lander.landed","id":"landed",
            "body":{"id":id,"platform":std::env::consts::OS,"arch":std::env::consts::ARCH,"repo":"demo","head":head,"purpose":"artifact","unit":"sample"}}});
        builder
            .doc_create(&format!("doc.builder.build.{id}"), row)
            .await
            .unwrap();
        builder.publish(event).await.unwrap();
        let end = |h: &MemoryHub| {
            h.stored().into_iter().find(|s| {
                matches!(
                    s.subject.as_str(),
                    "evt.tester.verdict" | "evt.tester.not_run"
                )
            })
        };
        memory.until(|h| end(h).is_some()).await;
        let result = end(&memory).unwrap().decode().unwrap().body;
        let run = &result["id"];
        assert_eq!(result["build"], id, "{result}");
        if valid {
            assert_eq!(result["status"], "pass", "{result}");
            let log = ask(&operator, "log", json!({"id":run,"step":"check"})).await;
            let bytes = STANDARD.decode(log["data"].as_str().unwrap()).unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("pack passed"));
        } else {
            assert_eq!(result["status"], "not-run", "{result}");
            assert!(
                result.to_string().contains("invalid artifact path"),
                "{result}"
            );
        }
        stop.unbounded_send(()).unwrap();
        serve.abort();
    };
    let (result, ()) = tokio::join!(server, run);
    result.unwrap();
    assert!(
        FileLock::try_lock(&root.join("tester.lock"))
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn standby_takes_over_and_refuses_a_path_that_leaves_the_pack() {
    exercise(tempfile::tempdir().unwrap().path(), false).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_runs_the_packed_powershell_steps_and_returns_the_log() {
    exercise(tempfile::tempdir().unwrap().path(), true).await;
}

#[cfg(windows)]
#[test]
fn tests_cannot_enter_a_pack_through_a_junction() {
    use hgl_ai_tester::exec::local::Input;
    use sha2::{Digest, Sha256};
    let at = tempfile::tempdir().unwrap();
    let pack = at.path().join("pack");
    let outside = at.path().join("outside");
    std::fs::create_dir(&pack).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("program"), b"not in pack").unwrap();
    let link = pack.join("tests");
    assert!(
        std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .status()
            .unwrap()
            .success()
    );
    let digest = Sha256::digest(b"not in pack").into();
    assert!(Input::freeze(&pack, &link.join("program"), digest).is_err());
    std::fs::remove_dir(link).unwrap();
}

#[cfg(windows)]
#[test]
fn a_live_log_can_be_written_and_rotated_while_a_snapshot_is_open() {
    use std::io::{Read, Write};
    let root = tempfile::tempdir().unwrap();
    let dir = hgl_ai_kit::windows::Directory::open(root.path(), false).unwrap();
    let path = root.path().join("step.log");
    let mut writer = std::fs::File::create(&path).unwrap();
    writer.write_all(b"old").unwrap();
    let mut snapshot = dir.snapshot("step.log").unwrap();
    writer.write_all(b" failure").unwrap();
    drop(writer);
    std::fs::rename(&path, root.path().join("first.log")).unwrap();
    std::fs::write(path, "retry").unwrap();
    let mut data = String::new();
    snapshot.read_to_string(&mut data).unwrap();
    assert_eq!(data, "old failure");
}

#[cfg(windows)]
#[tokio::test]
async fn lost_owner_leaves_a_guard_before_a_live_descendant_can_run() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{CreateEventW, INFINITE, WaitForMultipleObjects},
    };
    if let Some(root) = std::env::var_os("TESTER_OWNER_ROOT") {
        exercise(Path::new(&root), true).await;
        panic!("descendant should still be running");
    }
    let root = tempfile::tempdir().unwrap();
    let name = format!("Local\\tester-ready-{}", std::process::id());
    let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
    // SAFETY: terminated name. The new non-inheritable event is owned until the wait ends.
    let ready = unsafe {
        let event = CreateEventW(std::ptr::null(), 1, 0, wide.as_ptr());
        assert!(!event.is_null());
        OwnedHandle::from_raw_handle(event)
    };
    let mut owner = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "packed_service::lost_owner_leaves_a_guard_before_a_live_descendant_can_run",
        ])
        .env("TESTER_OWNER_ROOT", root.path())
        .env("TESTER_DESCENDANT_READY", name)
        .spawn()
        .unwrap();
    let handles = [ready.as_raw_handle(), owner.as_raw_handle()];
    // SAFETY: the two handle owners remain live through the wait.
    let woke = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
    let _ = owner.kill();
    owner.wait().unwrap();
    assert_eq!(woke, WAIT_OBJECT_0);
    let cfg = serde_json::from_value(json!({"host":HOST,"root":root.path()})).unwrap();
    let lane = Lane::new(cfg).unwrap();
    let (memory, _) = MemoryHub::scripted();
    let worker = hgl_ai_tester::service::Worker::new(lane);
    let result = worker
        .start(Arc::new(memory.connect("tester.test-a")))
        .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("unconfirmed step job cleanup")
    );
}
