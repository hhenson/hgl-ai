/// The cases behind the integration feature: the release build's integration step.
#[cfg(feature = "integration")]
mod integration {
    use super::*;

    #[test]
    fn fake_launcher_refusal_never_executes_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let run = fixture(tmp.path(), Role::BuilderStep, Mode::MultiUser);
        let launcher = tmp.path().join("launcher");
        let marker = tmp.path().join("ran");
        // A child writes it, since a fork by another test can inherit this process's
        // writable descriptor and make exec fail with ETXTBSY on Linux.
        let made = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf %s "$1" >"$2" && chmod 700 "$2""#, "sh"])
            .arg("#!/bin/sh\nwhile [ \"$1\" = -D ]; do shift 2; done\n[ \"$1\" = -p ] || exit 2\nshift 2\n[ \"$REFUSE\" != yes ] || exit 71\nexec \"$@\"\n")
            .arg(&launcher)
            .status()
            .unwrap();
        assert!(made.success());
        for refuse in [true, false] {
            let status = run
                .with_launcher(&launcher, OsStr::new("/usr/bin/touch"))
                .unwrap()
                .arg(&marker)
                .env("REFUSE", if refuse { "yes" } else { "no" })
                .status()
                .unwrap();
            assert_eq!(status.success(), !refuse);
            assert_eq!(marker.exists(), !refuse);
        }
    }
}
