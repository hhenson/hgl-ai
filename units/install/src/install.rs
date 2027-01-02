/// The real root, and the folder where it keeps what this program reads.
#[cfg(not(test))]
fn root_of(_home: &std::path::Path) -> refusal::Root {
    refusal::Root {
        uid: 0,
        kept: "/etc/hgl-v3".into(),
        top: "/".into(),
    }
}

include!("main.rs");
