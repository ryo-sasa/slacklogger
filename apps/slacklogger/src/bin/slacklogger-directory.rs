fn main() -> std::process::ExitCode {
    slacklogger::directory_runtime::run(std::env::args_os())
}
