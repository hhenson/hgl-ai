//! Exercise the OS limit in a dedicated test process.

#![cfg(all(feature = "integration", any(target_os = "linux", target_os = "macos")))]

use hgl_ai_kit::nofile::{Limits, in_force, limits, raise, set};

#[test]
fn raising_the_soft_limit_preserves_the_hard_limit_and_is_idempotent() {
    let initial = limits().unwrap();
    let given = Limits {
        soft: (initial.soft / 2).min(256),
        ..initial
    };
    set(given).unwrap();
    assert_eq!(limits().unwrap(), given);

    let raised = raise(given).unwrap().unwrap();
    let after = limits().unwrap();
    assert!(raised > given.soft);
    assert_eq!(after.soft, raised);
    assert_eq!(after.hard, given.hard);
    let effective = in_force().unwrap();
    assert!(effective > given.soft && effective <= raised);
    assert_eq!(raise(after).unwrap(), None);

    set(given).unwrap();
    assert_eq!(limits().unwrap(), given);
}
