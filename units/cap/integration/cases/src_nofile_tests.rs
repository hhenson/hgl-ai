/// This process's own limit: the release build's integration step.
#[cfg(feature = "integration")]
mod integration {
    use super::*;

    #[test]
    fn raise_reaches_the_hard_limit_and_is_idempotent() {
        let before = limits().expect("this process has an RLIMIT_NOFILE");
        let raised = raise().expect("raising RLIMIT_NOFILE");
        let after = limits().expect("this process has an RLIMIT_NOFILE");
        assert!(after.soft >= before.soft, "the soft limit never drops");
        assert_eq!(after.soft, raised.unwrap_or(before.soft));
        assert_eq!(raise().expect("the second raise"), None);
    }
}
