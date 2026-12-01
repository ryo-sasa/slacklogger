// Shared by destructive integration-test setup. Never include URLs in a
// panic: they may contain the dedicated test role's password.
use sqlx::postgres::PgConnectOptions;
use std::str::FromStr;

pub fn assert_dedicated_test_databases(owner_url: &str, app_url: &str) {
    assert!(
        std::env::var("SLACKLOGGER_MODE").as_deref() == Ok("d0"),
        "database tests require SLACKLOGGER_MODE=d0"
    );
    assert!(
        allowed_pair(owner_url, app_url),
        "database tests require matching dedicated loopback test databases and separate owner/app roles"
    );
}

fn allowed_pair(owner_url: &str, app_url: &str) -> bool {
    let (Ok(owner), Ok(app)) = (
        PgConnectOptions::from_str(owner_url),
        PgConnectOptions::from_str(app_url),
    ) else {
        return false;
    };
    let allowed_target = matches!(
        (owner.get_host(), owner.get_port(), owner.get_database()),
        ("127.0.0.1", 55432, Some("slacklogger_test"))
            | ("127.0.0.1", 55433, Some("slacklogger_tde_test"))
    );
    allowed_target
        && owner.get_host() == app.get_host()
        && owner.get_port() == app.get_port()
        && owner.get_database() == app.get_database()
        && owner.get_username() == "slacklogger_owner"
        && app.get_username() == "slacklogger_app"
}

#[cfg(test)]
mod tests {
    use super::allowed_pair;

    #[test]
    fn database_guard_rejects_runtime_remote_and_mismatched_targets() {
        // Fake values only. These checks never open a database connection.
        let owner = "postgres://slacklogger_owner:synthetic@127.0.0.1:55432/slacklogger_test";
        let app = "postgres://slacklogger_app:synthetic@127.0.0.1:55432/slacklogger_test";
        assert!(allowed_pair(owner, app));
        assert!(!allowed_pair(
            &owner.replace("slacklogger_test", "slacklogger_dev"),
            app
        ));
        assert!(!allowed_pair(
            owner,
            &app.replace("slacklogger_test", "slacklogger_dev")
        ));
        assert!(!allowed_pair(
            &owner.replace("127.0.0.1", "example.invalid"),
            app
        ));
        assert!(!allowed_pair(owner, owner));
        assert!(!allowed_pair("invalid", app));
        let tde_owner = owner.replace("55432/slacklogger_test", "55433/slacklogger_tde_test");
        let tde_app = app.replace("55432/slacklogger_test", "55433/slacklogger_tde_test");
        assert!(allowed_pair(&tde_owner, &tde_app));
        assert!(!allowed_pair(&tde_owner, app));
    }
}
