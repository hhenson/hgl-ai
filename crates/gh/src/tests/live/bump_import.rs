use hgl_ai_bus::BusError;

use crate::release::load;

async fn import_config(
    bus: &hgl_ai_bus::Bus,
    repo: &str,
    text: &str,
) -> crate::Result<Option<u64>> {
    crate::release::import_config(
        bus,
        &crate::testutil::settings(),
        &crate::lock::HubLocks,
        repo,
        text,
        false,
    )
    .await
}

use super::{bus, hub};

const CONFIG: &str = include_str!("../../../../../release.toml");
const KEY: &str = "release.hgl-ai";

#[tokio::test]
async fn concurrent_import_and_restart_keep_one_revision() {
    let Some(hub) = hub() else { return };
    let first = bus(&hub).await;
    let second = bus(&hub).await;
    let (a, b) = tokio::join!(
        import_config(&first, "hgl-ai", CONFIG),
        import_config(&second, "HGL-AI", CONFIG)
    );
    let revision = a.unwrap().unwrap();
    assert_eq!(Some(revision), b.unwrap());
    assert_eq!(first.build_history(KEY).await.unwrap().len(), 1);
    drop(first);
    drop(second);

    let restarted = bus(&hub).await;
    assert_eq!(load(&restarted, "hgl-ai").await.unwrap().1, revision);
    assert_eq!(
        import_config(&restarted, "hgl-ai", CONFIG).await.unwrap(),
        Some(revision)
    );
    assert!(
        import_config(&restarted, "hgl-ai", "broken TOML")
            .await
            .is_err()
    );
    assert_eq!(restarted.build_history(KEY).await.unwrap().len(), 1);
}

#[tokio::test]
async fn release_storage_refuses_one_of_two_writes_at_the_same_revision() {
    let Some(hub) = hub() else { return };
    let first = bus(&hub).await;
    let second = bus(&hub).await;
    let old = import_config(&first, "hgl-ai", CONFIG)
        .await
        .unwrap()
        .unwrap();
    let text_a = CONFIG.replace("110m", "90m");
    let text_b = CONFIG.replace("110m", "100m");
    let (a, b) = tokio::join!(
        first.build_update(KEY, text_a.as_bytes(), old),
        second.build_update(KEY, text_b.as_bytes(), old)
    );
    let (revision, value) = match (a, b) {
        (Ok(rev), Err(BusError::Conflict { expected, .. })) if expected == old => (rev, text_a),
        (Err(BusError::Conflict { expected, .. }), Ok(rev)) if expected == old => (rev, text_b),
        pair => panic!("expected one successful writer and one conflict: {pair:?}"),
    };
    let stored = first.build_get(KEY).await.unwrap().unwrap();
    assert_eq!(stored.revision, revision);
    assert_eq!(stored.value, value.as_bytes());
    assert_eq!(first.build_history(KEY).await.unwrap().len(), 2);
}

#[path = "bump_execute.rs"]
mod execution;
