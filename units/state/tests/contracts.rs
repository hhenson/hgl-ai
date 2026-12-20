use hgl_ai_kit::testing::contract;
use std::path::{Path, PathBuf};

fn roots() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts");
    root.read_dir()
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect()
}
#[tokio::test]
async fn service() {
    contract::service(&roots(), Path::new("unit.toml"), hgl_ai_state::start)
        .await
        .assert_clean();
}

#[tokio::test]
async fn retention() {
    contract::documents(&roots(), Path::new("unit.toml"), |hub, name| async move {
        hgl_ai_state::command::rules(hub.as_ref(), &name)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
    .await
    .assert_clean();
}
