fn main() -> std::process::ExitCode {
    slacklogger::avatar_runtime::run(std::env::args_os())
}
