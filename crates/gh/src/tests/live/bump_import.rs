use hgl_ai_bus::BusError;

use crate::bump;

use super::{bus, hub};

const CONFIG: &str = include_str!("../../../../../release.toml");
const KEY: &str = "release.hgl-ai";

#[tokio::test]
async fn concurrent_import_and_restart_keep_one_revision() {
    let Some(hub) = hub() else { return };
    let first = bus(&hub).await;
    let second = bus(&hub).await;
    let (a, b) = tokio::join!(
        bump::import(&first, "hgl-ai", CONFIG),
        bump::import(&second, "HGL-AI", CONFIG)
    );
    let revision = a.unwrap();
    assert_eq!(revision, b.unwrap());
    assert_eq!(first.build_history(KEY).await.unwrap().len(), 1);
    drop(first);
    drop(second);

    let restarted = bus(&hub).await;
    assert_eq!(bump::load(&restarted, "hgl-ai").await.unwrap().1, revision);
    assert_eq!(
        bump::import(&restarted, "hgl-ai", CONFIG).await.unwrap(),
        revision
    );
    assert!(
        bump::import(&restarted, "hgl-ai", "broken TOML")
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
    let old = bump::import(&first, "hgl-ai", CONFIG).await.unwrap();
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
