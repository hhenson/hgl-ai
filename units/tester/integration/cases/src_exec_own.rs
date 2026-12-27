#[test]
fn a_copy_that_does_not_run_as_a_step_is_refused() {
    for text in ["no program", "#!/bin/sh\nexit 0\n", "#!/nowhere/sh\n"] {
        let (_place, dir, program) = site(text);
        let e = Own::keep(&dir, File::open(&program).unwrap()).unwrap_err();
        assert!(e.to_string().contains("program does not run, "), "{e}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "it takes it back");
    }
    let (_place, dir, program) = site("#!/bin/sh\n[ \"$*\" = --tester-exec-packed ] && printf R\n");
    Own::keep(&dir, File::open(&program).unwrap()).unwrap();
}
