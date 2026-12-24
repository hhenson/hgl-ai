//! What a step reserves follows from the records of former runs (hgl-ai#4398).
use super::stated::another;
use super::*;

const RECIPE: &str = "artifacts/pack/tests.toml";
/// What the cap double says that each step used.
const PEAK: u64 = 64 << 20;
const MIB: u64 = 1 << 20;

fn settings(dir: &Path, figures: &str) {
    let text = format!(
        "[tester]\nhost='test-a'\nroot={dir:?}\n[tester.resources]\nconcurrency=1\n\
         step_reserve_gib=0\n{figures}\n"
    );
    std::fs::write(dir.join("host.toml"), text).unwrap();
}

async fn begin(p: &Player, e: &Examples, dir: &Path) -> (Worker, Running) {
    let path = dir.join("host.toml");
    let mut cfg: crate::lane::Settings = hgl_ai_kit::settings::load_from(&path, "tester").unwrap();
    cfg.host_file = Some(path);
    let w = Worker::new(Lane::new(cfg).unwrap());
    let h = p.connect("tester");
    w.start(h.clone()).await.unwrap();
    let service = serve(h, e, &w).await;
    (w, service)
}

#[tokio::test]
async fn a_later_run_reserves_what_the_records_show_also_after_a_restart() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let recipe = b"repo='demo'\nunit='builder'\n[[step]]\nname='unit'\nrun='tests/check'\n\
        parser='cargo'\nmemcap_gb=1\n";
    let own = BTreeMap::from([(RECIPE.to_owned(), recipe.to_vec())]);
    let (built, server) = pack_with(&p, own).await;
    let first = tempfile::tempdir().unwrap();
    settings(first.path(), "");
    let (mut w, mut service) = begin(&p, &e, first.path()).await;
    // Nothing on the disk of the first start is there for the second.
    let second = tempfile::tempdir().unwrap();
    for (n, reserved) in [
        1024 * MIB,
        PEAK + 256 * MIB,
        PEAK + 256 * MIB,
        PEAK + 8 * MIB,
    ]
    .into_iter()
    .enumerate()
    {
        let build = match n {
            0 => built.clone(),
            n => another(&p, &built, &format!("20261219-09050{n}-ab12cd"), |_| {}).await,
        };
        match n {
            2 => {
                service.stop().await.unwrap();
                w.shutdown().await;
                settings(second.path(), "");
                (w, service) = begin(&p, &e, second.path()).await;
            }
            // While the service runs.
            3 => settings(second.path(), "step_peak_margin_mib=8"),
            _ => {}
        }
        deliver_build(&mut p, &mut service, &build).await;
        w.drained().await;
        let h = p.connect("tester");
        let runs = crate::service::records(h.as_ref()).await.unwrap();
        let run = runs.iter().find(|r| r["build"] == build["body"]["id"]);
        let run = run.unwrap();
        assert_eq!(run["status"], "pass", "{run}");
        let row = &run["steps"][0];
        assert_eq!(row["reserved_bytes"], reserved, "run {n}: {row}");
        assert_eq!(row["peak_bytes"], PEAK);
        let shown = crate::summary::render(&serde_json::from_value(run.clone()).unwrap());
        assert!(shown.contains(" reserved ") && shown.contains(" peak "));
    }
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}
