/// This process's own limit, and that of a program which it starts then.
#[tokio::test]
async fn a_started_program_keeps_the_limit_from_before_the_raise() {
    let name = "a_started_program_keeps_the_limit_from_before_the_raise";
    if !crate::alone(module_path!(), name).await {
        return;
    }
    let hard = limits().unwrap().hard;
    let given = Limits {
        soft: (hard / 2).min(256),
        hard,
    };
    set(given).unwrap();
    let said = start();
    let raised = limits().unwrap();
    assert!(raised.soft > given.soft && raised.hard == hard, "{said}");
    assert!(!said.contains("could not"), "{said}");
    // It is the highest that the kernel takes.
    let more = Limits {
        soft: raised.soft.saturating_add(1),
        hard,
    };
    assert!(raised.soft == hard || set(more).is_err(), "{said}");

    let mut command = tokio::process::Command::new("sh");
    command.args(["-c", "ulimit -Sn"]);
    keep(&mut command);
    let out = command.output().await.unwrap();
    let kept = String::from_utf8(out.stdout).unwrap();
    assert_eq!(kept.trim(), given.soft.to_string());
    assert_eq!(limits().unwrap(), raised);
}
