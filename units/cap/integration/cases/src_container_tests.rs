/// The host's cgroups and sessions: the release build's integration step.
#[cfg(feature = "integration")]
mod integration {
    use super::*;

    #[test]
    fn only_a_record_container_is_looked_up() {
        let nonce = "0123456789abcdef0123456789abcdef";
        let (_, parent) = record_scope(nonce);
        assert_eq!(members(&parent, Some("run-1.scope")), None);
        assert_eq!(
            empty(&parent, Some("run-1.scope"), Duration::ZERO),
            (false, false)
        );
        for other in [
            "app.slice",
            "app-hgl_ai_turn_x.slice",
            "app-hgl_ai_rec_0123.slice",
            &format!("app-hgl_ai_rec_{nonce}.scope"),
        ] {
            assert_eq!(members(other, None), None);
            assert_eq!(empty(other, None, Duration::ZERO), (false, false));
        }
    }

    #[test]
    fn an_invalid_session_or_nonce_reaches_no_process() {
        let nonce = "0123456789abcdef0123456789abcdef";
        // SAFETY: getsid(0) has no preconditions.
        let own = u32::try_from(unsafe { libc::getsid(0) }).unwrap();
        let session = |sid, nonce, leader| Session { sid, leader, nonce };
        let none = |s: &Session| session_members(s).unwrap().is_empty();
        assert!(none(&session(0, nonce, None)));
        assert!(none(&session(1, nonce, None)));
        assert!(none(&session(own, "not a nonce", None)));
        // This process's session holds no process with a fresh nonce, and a leader whose
        // start token is not the recorded one is not the command's.
        assert!(none(&session(own, nonce, None)));
        assert!(none(&session(own, nonce, Some(u64::MAX))));
    }
}
