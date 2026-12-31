/// This process's own limit, and that of a program which it starts then.
#[tokio::test]
async fn a_started_program_keeps_the_limit_from_before_the_raise() {
    let hard = limits().unwrap().hard;
    let given = Limits { soft: 200, hard };
    set(given).unwrap();
    let said = start();
    let raised = limits().unwrap();
    assert!(raised.soft > given.soft, "{said}");
    assert_eq!(raised.hard, hard);
    assert!(!said.contains("could not"), "{said}");

    let mut command = tokio::process::Command::new("sh");
    command.args(["-c", "ulimit -Sn"]);
    keep(&mut command);
    let out = command.output().await.unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "200");
    assert_eq!(limits().unwrap(), raised);
}
