/// Set in the process of its own that the case below runs in.
const ALONE: &str = "HGL_AI_TEST_NOFILE_ALONE";

/// The limit is the whole process's, so the case runs this program again for itself alone.
#[tokio::test]
async fn a_started_program_keeps_the_limit_from_before_the_raise() {
    if std::env::var_os(ALONE).is_some() {
        return keeps_the_limit().await;
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let name = format!("{module}::a_started_program_keeps_the_limit_from_before_the_raise");
    let out = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--nocapture"])
        .env(ALONE, "1")
        .output()
        .await
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{out:?}");
}

async fn keeps_the_limit() {
    let hard = limits().unwrap().hard;
    let most = ceiling().map_or(hard, |c| hard.min(c));
    let given = Limits {
        soft: (most / 2).min(256),
        hard,
    };
    set(given).unwrap();
    let said = start();
    let raised = limits().unwrap();
    assert_eq!(raised, Limits { soft: most, hard }, "{said}");

    let mut command = tokio::process::Command::new("sh");
    command.args(["-c", "ulimit -Sn"]);
    keep(&mut command);
    let out = command.output().await.unwrap();
    let kept = String::from_utf8(out.stdout).unwrap();
    assert_eq!(kept.trim(), given.soft.to_string());
    assert_eq!(limits().unwrap(), raised);
}
