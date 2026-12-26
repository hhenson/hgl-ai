/// A refusal is a result line of its own, the contract's `cannot-start`.
#[cfg(feature = "integration")]
#[tokio::test]
async fn a_run_that_cannot_start_writes_its_result() {
    let d = tempfile::tempdir().unwrap();
    let (cfg, binding) = setup(d.path());
    let ready = check(&cfg, &Args::parse(&full(d.path(), &binding)).unwrap()).unwrap();
    let mut lines = Vec::new();
    let (ok, result) = run(&cfg, &ready, b"hello", |v| lines.push(v.clone())).await;
    assert!(!ok);
    assert!(lines.is_empty());
    assert_eq!(result["line"], "result");
    assert_eq!(result["result_ok"], Value::Null);
    assert_eq!(result["ended"]["kind"], "cannot-start");
    assert_eq!(
        cannot_start("no such program"),
        json!({"line": "result", "result_ok": null,
               "ended": {"kind": "cannot-start", "why": "no such program"}})
    );
}
