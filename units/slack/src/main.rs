use hgl_ai_slack::program::SlackCmd;

fn main() -> std::process::ExitCode {
    hgl_ai_kit::command::main(&SlackCmd)
}
