fn main() -> std::process::ExitCode {
    slacklogger::membership_runtime::run(std::env::args_os())
}
