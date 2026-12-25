//! The root helper that restarts a Mac. Install copies it as `DIR/hgl-ai-reboot`, with
//! `DIR` that of deploy.
fn main() -> std::process::ExitCode {
    hgl_ai_deploy::mac::reboot::main()
}
