//! Fail-closed k22 production contract. No connections, credentials or file reads.
//! Admission does not establish DB identity, ACL correctness or ledger durability.
pub const MODE: &str = "production-k22";
pub const TEAM: &str = "T06QNS223C4";
pub const CHANNEL: &str = "C073XQXCZU6";
pub const VIEWER: &str = "U0BQL2WANKF";
pub const HOST: &str = "127.0.0.1";
pub const DATABASE: &str = "slacklogger_k22";
pub const DATABASE_PORT: u16 = 55434;
pub const API_PORT: u16 = 8082;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Migrate,
    LedgerImport,
    Serve,
    Collect,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AdmissionError {
    Mode,
    Endpoint,
    Role,
    Scope,
    Identity,
    Api,
    Manifest,
    Collector,
}

/// Values extracted from a parsed connection configuration, never a raw URL.
/// Deliberately no Debug implementation: callers must use fixed error labels.
pub struct Request<'a> {
    pub mode: Option<&'a str>,
    pub operation: Operation,
    pub host: &'a str,
    pub port: u16,
    pub database: Option<&'a str>,
    pub username: &'a str,
    pub socket: bool,
    pub team: &'a str,
    pub channel: &'a str,
    pub viewer: &'a str,
    pub api_port: u16,
    pub dev_ui: bool,
    pub reviewed_restore: bool,
    pub synthetic_slack_endpoint: bool,
    pub manifest_pin: Option<&'a str>,
}

pub fn validate(request: &Request<'_>) -> Result<(), AdmissionError> {
    if request.mode != Some(MODE) {
        return Err(AdmissionError::Mode);
    }
    if request.socket
        || request.host != HOST
        || request.port != DATABASE_PORT
        || request.database != Some(DATABASE)
    {
        return Err(AdmissionError::Endpoint);
    }
    let expected = match request.operation {
        Operation::Migrate => "slacklogger_owner",
        _ => "slacklogger_app",
    };
    if request.username != expected {
        return Err(AdmissionError::Role);
    }
    if request.team != TEAM || request.channel != CHANNEL {
        return Err(AdmissionError::Scope);
    }
    if request.viewer != VIEWER {
        return Err(AdmissionError::Identity);
    }
    if request.dev_ui || request.reviewed_restore || request.api_port != API_PORT {
        return Err(AdmissionError::Api);
    }
    if request.synthetic_slack_endpoint {
        return Err(AdmissionError::Collector);
    }
    if request.operation == Operation::LedgerImport
        && !request.manifest_pin.is_some_and(valid_sha256)
    {
        return Err(AdmissionError::Manifest);
    }
    Ok(())
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> Request<'static> {
        Request {
            mode: Some(MODE),
            operation: Operation::LedgerImport,
            host: HOST,
            port: DATABASE_PORT,
            database: Some(DATABASE),
            username: "slacklogger_app",
            socket: false,
            team: TEAM,
            channel: CHANNEL,
            viewer: VIEWER,
            api_port: API_PORT,
            dev_ui: false,
            reviewed_restore: false,
            synthetic_slack_endpoint: false,
            manifest_pin: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        }
    }
    #[test]
    fn fixed_contract_admits() {
        assert!(validate(&request()).is_ok());
    }
    #[test]
    fn mode_is_explicit() {
        for mode in [
            None,
            Some("d0"),
            Some("production"),
            Some("production-k22 "),
        ] {
            let mut r = request();
            r.mode = mode;
            assert!(validate(&r) == Err(AdmissionError::Mode));
        }
    }
    #[test]
    fn endpoints_are_exact() {
        for port in [0, 5432, 55433, 55435] {
            let mut r = request();
            r.port = port;
            assert!(validate(&r) == Err(AdmissionError::Endpoint));
        }
        for host in ["localhost", "::1", "0.0.0.0", "remote"] {
            let mut r = request();
            r.host = host;
            assert!(validate(&r) == Err(AdmissionError::Endpoint));
        }
        let mut r = request();
        r.socket = true;
        assert!(validate(&r) == Err(AdmissionError::Endpoint));
        for db in [None, Some("slacklogger_test"), Some("slacklogger_k22_test")] {
            let mut r = request();
            r.database = db;
            assert!(validate(&r) == Err(AdmissionError::Endpoint));
        }
    }
    #[test]
    fn roles_are_separate() {
        for op in [
            Operation::LedgerImport,
            Operation::Serve,
            Operation::Collect,
        ] {
            let mut r = request();
            r.operation = op;
            r.username = "slacklogger_owner";
            assert!(validate(&r) == Err(AdmissionError::Role));
        }
        let mut r = request();
        r.operation = Operation::Migrate;
        assert!(validate(&r) == Err(AdmissionError::Role));
        r.username = "slacklogger_owner";
        assert!(validate(&r).is_ok());
    }
    #[test]
    fn target_and_viewer_cannot_expand() {
        let mut r = request();
        r.team = "T_OTHER";
        assert!(validate(&r) == Err(AdmissionError::Scope));
        let mut r = request();
        r.channel = "C_OTHER";
        assert!(validate(&r) == Err(AdmissionError::Scope));
        let mut r = request();
        r.viewer = "U_OTHER";
        assert!(validate(&r) == Err(AdmissionError::Identity));
    }
    #[test]
    fn ui_restore_and_port_are_rejected() {
        let mut r = request();
        r.dev_ui = true;
        assert!(validate(&r) == Err(AdmissionError::Api));
        let mut r = request();
        r.reviewed_restore = true;
        assert!(validate(&r) == Err(AdmissionError::Api));
        let mut r = request();
        r.api_port = 8080;
        assert!(validate(&r) == Err(AdmissionError::Api));
    }
    #[test]
    fn external_manifest_pin_is_required() {
        for pin in [
            None,
            Some(""),
            Some("aaa"),
            Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaag"),
        ] {
            let mut r = request();
            r.manifest_pin = pin;
            assert!(validate(&r) == Err(AdmissionError::Manifest));
        }
    }
    #[test]
    fn production_collector_rejects_mock() {
        let mut r = request();
        r.operation = Operation::Collect;
        r.synthetic_slack_endpoint = true;
        assert!(validate(&r) == Err(AdmissionError::Collector));
    }
}
