fn main() -> std::process::ExitCode {
    slacklogger::attachment_cli::run(std::env::args_os())
}
