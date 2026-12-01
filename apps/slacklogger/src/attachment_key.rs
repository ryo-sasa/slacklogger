//! Loading the attachment service identity, shared by the Web runtime and the
//! `slacklogger-attachments` command.
//!
//! The identity comes either from an owner-only file or from an OpenBao KV v2
//! secret read over loopback HTTP. It is only held in memory. Errors carry a
//! fixed category and never an address, path, token or secret.

use crate::browser_runtime::read_private_file;
use archive_objects::{X25519Identity, parse_identity};
use serde::Deserialize;
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

const IDENTITY_FILE_LIMIT: usize = 4096;
const TOKEN_LIMIT: usize = 4096;
const RESPONSE_LIMIT: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum KeyError {
    #[error("attachment_key_configuration_invalid")]
    Configuration,
    #[error("attachment_key_file_invalid")]
    File,
    #[error("attachment_secret_store_unavailable")]
    Unavailable,
    #[error("attachment_secret_store_refused")]
    Refused,
    #[error("attachment_key_invalid")]
    Invalid,
}

/// `{"identity_file": "/…"}` or `{"openbao": {…}}`.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum KeyDocument {
    IdentityFile(PathBuf),
    Openbao(OpenBaoDocument),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenBaoDocument {
    pub address: String,
    pub mount: String,
    pub path: String,
    pub field: String,
    pub token_file: PathBuf,
}

/// A validated key location. Intentionally not Debug.
#[derive(Clone)]
pub enum KeySource {
    IdentityFile(PathBuf),
    OpenBao(OpenBao),
}

#[derive(Clone)]
pub struct OpenBao {
    base: String,
    secret: String,
    field: String,
    token_file: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TokenStatus {
    pub ttl_seconds: u64,
    pub renewable: bool,
}

impl KeySource {
    /// Offline validation of the location. No file or network access.
    pub fn parse(document: KeyDocument) -> Result<Self, KeyError> {
        match document {
            KeyDocument::IdentityFile(path) => {
                if !path.is_absolute() {
                    return Err(KeyError::Configuration);
                }
                Ok(Self::IdentityFile(path))
            }
            KeyDocument::Openbao(document) => OpenBao::parse(document).map(Self::OpenBao),
        }
    }

    pub async fn load(&self) -> Result<X25519Identity, KeyError> {
        match self {
            Self::IdentityFile(path) => {
                let bytes =
                    read_private_file(path, IDENTITY_FILE_LIMIT).map_err(|_| KeyError::File)?;
                let text = std::str::from_utf8(&bytes).map_err(|_| KeyError::Invalid)?;
                parse_identity(text).map_err(|_| KeyError::Invalid)
            }
            Self::OpenBao(store) => store.identity().await,
        }
    }
}

fn segment(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

impl OpenBao {
    fn parse(document: OpenBaoDocument) -> Result<Self, KeyError> {
        let authority = document
            .address
            .strip_prefix("http://")
            .ok_or(KeyError::Configuration)?;
        // A literal loopback address with a port: no name lookup, no path.
        let address: SocketAddr = authority.parse().map_err(|_| KeyError::Configuration)?;
        let loopback = match address.ip() {
            IpAddr::V4(ip) => ip.is_loopback(),
            IpAddr::V6(ip) => ip.is_loopback(),
        };
        if !loopback || address.port() == 0 {
            return Err(KeyError::Configuration);
        }
        let path: Vec<&str> = document.path.split('/').collect();
        if !segment(&document.mount)
            || path.len() > 8
            || !path.iter().all(|part| segment(part))
            || !segment(&document.field)
            || !document.token_file.is_absolute()
        {
            return Err(KeyError::Configuration);
        }
        Ok(Self {
            base: format!("http://{address}/v1"),
            secret: format!("{}/data/{}", document.mount, document.path),
            field: document.field,
            token_file: document.token_file,
        })
    }

    fn token(&self) -> Result<String, KeyError> {
        let bytes = read_private_file(&self.token_file, TOKEN_LIMIT).map_err(|_| KeyError::File)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| KeyError::File)?;
        let token = text.strip_suffix('\n').unwrap_or(text);
        if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(KeyError::File);
        }
        Ok(token.to_owned())
    }

    /// One bounded request with the current token file, without proxies or
    /// redirects.
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<serde_json::Value, KeyError> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| KeyError::Unavailable)?;
        let mut token =
            reqwest::header::HeaderValue::from_str(&self.token()?).map_err(|_| KeyError::File)?;
        token.set_sensitive(true);
        let mut response = client
            .request(method, format!("{}/{path}", self.base))
            .header("X-Vault-Token", token)
            .send()
            .await
            .map_err(|_| KeyError::Unavailable)?;
        let status = response.status();
        if status.is_client_error() {
            return Err(KeyError::Refused);
        }
        if !status.is_success() {
            return Err(KeyError::Unavailable);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| KeyError::Unavailable)? {
            if body.len() + chunk.len() > RESPONSE_LIMIT {
                return Err(KeyError::Invalid);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| KeyError::Invalid)
    }

    async fn identity(&self) -> Result<X25519Identity, KeyError> {
        let value = self.request(reqwest::Method::GET, &self.secret).await?;
        let text = value["data"]["data"][&self.field]
            .as_str()
            .ok_or(KeyError::Invalid)?;
        parse_identity(text).map_err(|_| KeyError::Invalid)
    }

    pub async fn token_status(&self) -> Result<TokenStatus, KeyError> {
        let value = self
            .request(reqwest::Method::GET, "auth/token/lookup-self")
            .await?;
        Ok(TokenStatus {
            ttl_seconds: value["data"]["ttl"].as_u64().ok_or(KeyError::Invalid)?,
            renewable: value["data"]["renewable"]
                .as_bool()
                .ok_or(KeyError::Invalid)?,
        })
    }

    /// Renew the periodic token and report its new remaining seconds.
    pub async fn renew_token(&self) -> Result<u64, KeyError> {
        let value = self
            .request(reqwest::Method::POST, "auth/token/renew-self")
            .await?;
        value["auth"]["lease_duration"]
            .as_u64()
            .ok_or(KeyError::Invalid)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::Arc};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::Mutex,
    };

    pub(crate) fn private_file(directory: &Path, name: &str, content: &str) -> PathBuf {
        let path = directory.join(name);
        fs::write(&path, content).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    pub(crate) fn private_directory() -> PathBuf {
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("slacklogger-key-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    /// A synthetic OpenBao that answers each connection with the next response
    /// and records the request heads.
    async fn fake_store(responses: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).await.unwrap() == 0 {
                        break;
                    }
                    head.push(byte[0]);
                }
                seen.lock()
                    .await
                    .push(String::from_utf8_lossy(&head).into_owned());
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nlocation: http://127.0.0.1:1/\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (address, requests)
    }

    fn openbao(address: String, token_file: PathBuf) -> OpenBaoDocument {
        OpenBaoDocument {
            address,
            mount: "k22".to_owned(),
            path: "attachments/service".to_owned(),
            field: "identity".to_owned(),
            token_file,
        }
    }

    #[test]
    fn only_loopback_literals_and_plain_segments_are_accepted() {
        let token = PathBuf::from("/synthetic/token");
        assert!(OpenBao::parse(openbao("http://127.0.0.1:18206".into(), token.clone())).is_ok());
        assert!(OpenBao::parse(openbao("http://[::1]:18206".into(), token.clone())).is_ok());
        for address in [
            "https://127.0.0.1:18206",
            "http://localhost:18206",
            "http://10.0.0.1:18206",
            "http://127.0.0.1:0",
            "http://127.0.0.1",
            "http://127.0.0.1:18206/v1",
            "http://user@127.0.0.1:18206",
        ] {
            assert!(
                OpenBao::parse(openbao(address.into(), token.clone())).is_err(),
                "{address}"
            );
        }
        for path in ["", "a//b", "../sys", "a/..", "a?b", "a b"] {
            let mut document = openbao("http://127.0.0.1:1".into(), token.clone());
            document.path = path.to_owned();
            assert!(OpenBao::parse(document).is_err(), "{path}");
        }
        assert!(serde_json::from_str::<KeyDocument>(r#"{"identity_file":"/a","x":1}"#).is_err());
        assert!(serde_json::from_str::<KeyDocument>(r#"{"identity_file":"/a"}"#).is_ok());
    }

    #[tokio::test]
    async fn identity_is_read_with_the_token_and_nothing_else_is_followed() {
        let directory = private_directory();
        let identity = age::x25519::Identity::generate();
        let secret = {
            use age::secrecy::ExposeSecret;
            identity.to_string().expose_secret().to_owned()
        };
        let ok = serde_json::json!({"data": {"data": {"identity": secret}}}).to_string();
        let status = r#"{"data":{"ttl":3600,"renewable":true}}"#.to_owned();
        let renewed = r#"{"auth":{"lease_duration":7200}}"#.to_owned();
        let (address, requests) = fake_store(vec![
            (200, ok),
            (200, status),
            (200, renewed),
            (403, "{}".to_owned()),
            (307, "{}".to_owned()),
            (503, "{}".to_owned()),
            (200, r#"{"data":{"data":{}}}"#.to_owned()),
        ])
        .await;
        let token_file = private_file(&directory, "token", "synthetic-token\n");
        let source =
            KeySource::parse(KeyDocument::Openbao(openbao(address, token_file.clone()))).unwrap();
        let loaded = source.load().await.unwrap();
        assert_eq!(
            loaded.to_public().to_string(),
            identity.to_public().to_string()
        );
        let KeySource::OpenBao(store) = &source else {
            unreachable!()
        };
        assert_eq!(
            store.token_status().await,
            Ok(TokenStatus {
                ttl_seconds: 3600,
                renewable: true
            })
        );
        assert_eq!(store.renew_token().await, Ok(7200));
        for expected in [
            KeyError::Refused,
            KeyError::Unavailable,
            KeyError::Unavailable,
            KeyError::Invalid,
        ] {
            assert_eq!(source.load().await.err(), Some(expected));
        }
        let requests = requests.lock().await;
        assert!(requests[0].starts_with("GET /v1/k22/data/attachments/service HTTP/1.1\r\n"));
        assert!(requests[2].starts_with("POST /v1/auth/token/renew-self HTTP/1.1\r\n"));
        assert!(
            requests
                .iter()
                .all(|head| head.contains("x-vault-token: synthetic-token\r\n"))
        );
        // A token file that other users can read is not used.
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(source.load().await.err(), Some(KeyError::File));
        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn identity_file_must_be_private() {
        let directory = private_directory();
        let identity = age::x25519::Identity::generate();
        let text = {
            use age::secrecy::ExposeSecret;
            format!("{}\n", identity.to_string().expose_secret())
        };
        let path = private_file(&directory, "identity", &text);
        let source = KeySource::IdentityFile(path.clone());
        assert!(source.load().await.is_ok());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(source.load().await.err(), Some(KeyError::File));
        fs::remove_dir_all(directory).unwrap();
    }
}
