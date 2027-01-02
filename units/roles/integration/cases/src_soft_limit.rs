/// The limit is as far off on the runtime's clock as on the host's.
#[cfg(feature = "integration")]
#[test]
fn a_line_that_is_read_on_the_hosts_clock_keeps_its_distance() {
    let before = host_monotonic().unwrap();
    let hard_ms = (before + Duration::from_secs(600)).as_millis() as u64;
    let line = json!({"cap":"soft","limit":"time","soft":format!("{SOFT_MINS}m"),
        "hard_at_ms":hard_ms})
    .to_string();
    let Some(cap::Line::Soft(soft)) = cap::read_line(&line) else {
        panic!("invalid soft line: {line}");
    };
    let passed = Passed::from_soft(&soft);
    let after = host_monotonic().unwrap();
    let read = passed.timed.unwrap();
    let left = read.runtime(passed.hard.unwrap()).unwrap() - read.at;
    let hard = Duration::from_millis(hard_ms);
    assert!(left <= hard - before, "{left:?}");
    assert!(left >= hard.saturating_sub(after), "{left:?}");
}
