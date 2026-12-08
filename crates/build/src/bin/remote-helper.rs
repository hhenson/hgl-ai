//! The remote helper alone (`exec::remote_helper`), for the integration tests: a test
//! harness cannot be staged as one, and the hgl-ai binary is another package's
//! (hgl-ai#1445). Built only with `integration-tests`.

fn main() {
    use hgl_ai_build::exec::remote_helper;
    let mut args = std::env::args_os();
    if args.nth(1).as_deref() != Some(std::ffi::OsStr::new(remote_helper::ARG)) {
        eprintln!("usage: hgl-ai-remote-helper {} OP ...", remote_helper::ARG);
        std::process::exit(2);
    }
    std::process::exit(remote_helper::main(args));
}
