//! The root helper of one unit on a Mac. Install copies it as `DIR/hgl-ai-deploy`.
fn main() -> std::process::ExitCode {
    hgl_ai_deploy::mac::main()
}
