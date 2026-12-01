fn main() -> std::process::ExitCode {
    slacklogger::browser_runtime::run(std::env::args_os())
}
