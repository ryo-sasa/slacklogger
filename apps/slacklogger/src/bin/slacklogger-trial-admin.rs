fn main() -> std::process::ExitCode {
    slacklogger::trial_admin::run(std::env::args_os())
}
