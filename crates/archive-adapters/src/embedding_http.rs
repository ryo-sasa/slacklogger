//! HTTP adapter for the local, loopback-only real embedding service.
//!
//! This adapter treats the service as an untrusted local boundary: it checks
//! the numeric loopback endpoint, disables redirects, applies request and
//! response limits, validates the returned model contract, and rejects every
//! non-finite or incorrectly normalized vector.  It never logs request text,
//! bearer tokens, or upstream response bodies.

use archive_core::{ArchiveError, EmbeddingChunk, EmbeddingKind, EmbeddingProvider, ModelSpec};
use async_trait::async_trait;
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use std::fs;
use std::net::IpAddr;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

pub const DEFAULT_EMBEDDING_URL: &str = "http://127.0.0.1:8091";
pub const REAL_MODEL_NAME: &str = "intfloat/multilingual-e5-small";
pub const REAL_MODEL_REVISION: &str = "614241f622f53c4eeff9890bdc4f31cfecc418b3";
pub const REAL_MODEL_DIMENSIONS: usize = 384;
pub const REAL_MODEL_UNIT: &str = "l2";
pub const MAX_EMBEDDING_REQUEST_BYTES: usize = 256 * 1024;
pub const MAX_EMBEDDING_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BEARER_BYTES: usize = 4096;

#[derive(Clone)]
pub struct HttpEmbeddingProvider {
    client: Client,
    endpoint: Url,
    bearer_token: String,
    expected_spec: ModelSpec,
}

#[derive(Debug, Deserialize)]
struct RemoteSpec {
    name: String,
    revision: String,
    dimensions: usize,
    is_fake: bool,
    unit: String,
}

#[derive(Debug, Deserialize)]
struct RemoteChunk {
    index: usize,
    vector: Vec<f32>,
}

#[derive(Debug, Deserialize)]
struct RemoteResponse {
    spec: RemoteSpec,
    kind: EmbeddingKind,
    chunks: Vec<RemoteChunk>,
}

#[derive(Debug, Deserialize)]
struct HealthResponse {
    ok: bool,
    spec: RemoteSpec,
}

#[derive(Debug, Deserialize)]
struct RemoteErrorEnvelope {
    error: Option<RemoteError>,
}

#[derive(Debug, Deserialize)]
struct RemoteError {
    code: String,
}

impl HttpEmbeddingProvider {
    pub fn new(base_url: &str, bearer_token: impl Into<String>) -> Result<Self, ArchiveError> {
        Self::with_spec(
            base_url,
            bearer_token,
            ModelSpec {
                name: REAL_MODEL_NAME.to_owned(),
                revision: REAL_MODEL_REVISION.to_owned(),
                dimensions: REAL_MODEL_DIMENSIONS,
                is_fake: false,
            },
        )
    }

    pub fn from_token_file(
        base_url: &str,
        token_path: impl AsRef<Path>,
    ) -> Result<Self, ArchiveError> {
        let metadata = fs::symlink_metadata(token_path.as_ref())
            .map_err(|_| ArchiveError::InvalidInput("embedding_token_unavailable"))?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Err(ArchiveError::InvalidInput("embedding_token_file_invalid"));
        }
        if metadata.len() > (MAX_BEARER_BYTES + 1) as u64 {
            return Err(ArchiveError::InvalidInput("embedding_token_invalid"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(ArchiveError::InvalidInput("embedding_token_permissions"));
            }
        }
        let mut token = fs::read_to_string(token_path.as_ref())
            .map_err(|_| ArchiveError::InvalidInput("embedding_token_unavailable"))?;
        if token.ends_with('\n') {
            token.pop();
            if token.ends_with('\r') {
                token.pop();
            }
        }
        validate_token(&token)?;
        Self::new(base_url, token)
    }

    pub fn with_spec(
        base_url: &str,
        bearer_token: impl Into<String>,
        expected_spec: ModelSpec,
    ) -> Result<Self, ArchiveError> {
        expected_spec.validate()?;
        if expected_spec.is_fake {
            return Err(ArchiveError::InvalidInput(
                "real_provider_requires_real_spec",
            ));
        }
        let token = bearer_token.into();
        validate_token(&token)?;
        let endpoint = parse_loopback_endpoint(base_url)?;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .build()
            .map_err(|_| ArchiveError::Unavailable)?;
        Ok(Self {
            client,
            endpoint,
            bearer_token: token,
            expected_spec,
        })
    }

    pub fn spec(&self) -> ModelSpec {
        self.expected_spec.clone()
    }

    /// Probe the authenticated local runtime and verify that it serves the
    /// exact model contract configured for this provider.  A constructed
    /// client only proves configuration; semantic readiness requires this
    /// live check as well.
    pub async fn check_health(&self) -> Result<(), ArchiveError> {
        let mut endpoint = self.endpoint.clone();
        endpoint.set_path("/health");
        let response = self
            .client
            .get(endpoint)
            .bearer_auth(&self.bearer_token)
            .send()
            .await
            .map_err(|_| ArchiveError::Unavailable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(map_http_status(status));
        }
        let bytes = read_bounded_response(response).await?;
        let health: HealthResponse = serde_json::from_slice(&bytes)
            .map_err(|_| ArchiveError::InvalidInput("embedding_health_invalid"))?;
        if !health.ok {
            return Err(ArchiveError::Unavailable);
        }
        if !self.response_spec_matches(&health.spec) {
            return Err(ArchiveError::InvalidInput("embedding_spec_mismatch"));
        }
        Ok(())
    }

    async fn request_chunks(
        &self,
        kind: EmbeddingKind,
        text: &str,
    ) -> Result<Vec<EmbeddingChunk>, ArchiveError> {
        // Keep the serialized body bounded before it enters reqwest.  This is
        // an input guard, not a truncation policy; the service performs its
        // own token-aware query/passage checks and returns an explicit error.
        if text.len() > MAX_EMBEDDING_REQUEST_BYTES {
            return Err(ArchiveError::InvalidInput("embedding_request_too_large"));
        }
        let kind_wire = match kind {
            EmbeddingKind::Query => "query",
            EmbeddingKind::Passage => "passage",
        };
        let body = serde_json::to_vec(&serde_json::json!({
            "kind": kind_wire,
            "text": text,
        }))
        .map_err(|_| ArchiveError::InvalidInput("embedding_request_invalid"))?;
        if body.len() > MAX_EMBEDDING_REQUEST_BYTES {
            return Err(ArchiveError::InvalidInput("embedding_request_too_large"));
        }

        let response = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(&self.bearer_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| ArchiveError::Unavailable)?;
        let status = response.status();
        if !status.is_success() {
            return map_http_error(status, response).await;
        }
        let bytes = read_bounded_response(response).await?;
        let decoded: RemoteResponse = serde_json::from_slice(&bytes)
            .map_err(|_| ArchiveError::InvalidInput("embedding_response_invalid"))?;
        self.validate_response(kind, decoded)
    }

    fn validate_response(
        &self,
        expected_kind: EmbeddingKind,
        response: RemoteResponse,
    ) -> Result<Vec<EmbeddingChunk>, ArchiveError> {
        if !self.response_spec_matches(&response.spec) || response.kind != expected_kind {
            return Err(ArchiveError::InvalidInput("embedding_spec_mismatch"));
        }
        if response.chunks.is_empty() {
            return Err(ArchiveError::InvalidInput("embedding_chunks_missing"));
        }
        let mut chunks = Vec::with_capacity(response.chunks.len());
        for (expected_index, remote_chunk) in response.chunks.into_iter().enumerate() {
            if remote_chunk.index != expected_index {
                return Err(ArchiveError::InvalidInput("embedding_chunk_order"));
            }
            let chunk = EmbeddingChunk {
                index: remote_chunk.index,
                vector: remote_chunk.vector,
            };
            chunk.validate(&self.expected_spec)?;
            chunks.push(chunk);
        }
        Ok(chunks)
    }

    fn response_spec_matches(&self, remote: &RemoteSpec) -> bool {
        let remote_spec = ModelSpec {
            name: remote.name.clone(),
            revision: remote.revision.clone(),
            dimensions: remote.dimensions,
            is_fake: remote.is_fake,
        };
        remote_spec.validate().is_ok()
            && remote.unit == REAL_MODEL_UNIT
            && remote_spec == self.expected_spec
            && !remote_spec.is_fake
    }
}

#[async_trait]
impl EmbeddingProvider for HttpEmbeddingProvider {
    fn spec(&self) -> ModelSpec {
        self.expected_spec.clone()
    }

    fn readiness(&self) -> bool {
        // The provider can only be constructed with a real, non-fake model
        // contract.  Availability is still checked on every request; a local
        // service outage becomes a safe Unavailable error.
        true
    }

    async fn health_check(&self) -> Result<(), ArchiveError> {
        self.check_health().await
    }

    async fn embed(&self, text: &str) -> Result<Vec<f32>, ArchiveError> {
        let chunks = self.embed_kind_chunks(EmbeddingKind::Passage, text).await?;
        one_vector(chunks)
    }

    async fn embed_query(&self, text: &str) -> Result<Vec<f32>, ArchiveError> {
        let chunks = self.embed_kind_chunks(EmbeddingKind::Query, text).await?;
        one_vector(chunks)
    }

    async fn embed_kind(&self, kind: EmbeddingKind, text: &str) -> Result<Vec<f32>, ArchiveError> {
        let chunks = self.embed_kind_chunks(kind, text).await?;
        one_vector(chunks)
    }

    async fn embed_chunks(&self, text: &str) -> Result<Vec<EmbeddingChunk>, ArchiveError> {
        self.embed_kind_chunks(EmbeddingKind::Passage, text).await
    }

    async fn embed_kind_chunks(
        &self,
        kind: EmbeddingKind,
        text: &str,
    ) -> Result<Vec<EmbeddingChunk>, ArchiveError> {
        self.request_chunks(kind, text).await
    }
}

fn one_vector(chunks: Vec<EmbeddingChunk>) -> Result<Vec<f32>, ArchiveError> {
    if chunks.len() != 1 {
        return Err(ArchiveError::InvalidInput("multiple_embedding_chunks"));
    }
    Ok(chunks.into_iter().next().expect("length checked").vector)
}

fn validate_token(token: &str) -> Result<(), ArchiveError> {
    if token.is_empty() || token.len() > MAX_BEARER_BYTES || token.chars().any(char::is_whitespace)
    {
        return Err(ArchiveError::InvalidInput("embedding_token_invalid"));
    }
    Ok(())
}

async fn read_bounded_response(mut response: reqwest::Response) -> Result<Vec<u8>, ArchiveError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_EMBEDDING_RESPONSE_BYTES as u64)
    {
        return Err(ArchiveError::InvalidInput("embedding_response_too_large"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ArchiveError::Unavailable)?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_EMBEDDING_RESPONSE_BYTES {
            return Err(ArchiveError::InvalidInput("embedding_response_too_large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parse_loopback_endpoint(base_url: &str) -> Result<Url, ArchiveError> {
    let mut url = Url::parse(base_url)
        .map_err(|_| ArchiveError::InvalidInput("embedding_endpoint_invalid"))?;
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ArchiveError::InvalidInput("embedding_endpoint_invalid"));
    }
    let host = url.host_str().ok_or(ArchiveError::InvalidInput(
        "embedding_endpoint_not_loopback",
    ))?;
    let ip = IpAddr::from_str(host)
        .map_err(|_| ArchiveError::InvalidInput("embedding_endpoint_not_loopback"))?;
    if !ip.is_loopback() {
        return Err(ArchiveError::InvalidInput(
            "embedding_endpoint_not_loopback",
        ));
    }
    url.set_path("/embed");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn map_http_status(status: StatusCode) -> ArchiveError {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ArchiveError::Unauthenticated,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
            ArchiveError::InvalidInput("embedding_request_rejected")
        }
        StatusCode::PAYLOAD_TOO_LARGE => ArchiveError::InvalidInput("embedding_request_too_large"),
        _ => ArchiveError::Unavailable,
    }
}

async fn map_http_error(
    status: StatusCode,
    response: reqwest::Response,
) -> Result<Vec<EmbeddingChunk>, ArchiveError> {
    if status != StatusCode::BAD_REQUEST {
        return Err(map_http_status(status));
    }
    let bytes = read_bounded_response(response).await?;
    let code = serde_json::from_slice::<RemoteErrorEnvelope>(&bytes)
        .ok()
        .and_then(|envelope| envelope.error)
        .map(|error| error.code);
    let error = match code.as_deref() {
        Some("query_too_long") => ArchiveError::InvalidInput("query_too_long"),
        Some("passage_too_long") => ArchiveError::InvalidInput("passage_too_long"),
        Some("empty_text") => ArchiveError::InvalidInput("empty_text"),
        Some("invalid_embedding_kind") => ArchiveError::InvalidInput("invalid_embedding_kind"),
        Some("invalid_embedding_text") => ArchiveError::InvalidInput("invalid_embedding_text"),
        _ => ArchiveError::InvalidInput("embedding_request_rejected"),
    };
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_requires_numeric_loopback_and_discards_path() {
        let endpoint = parse_loopback_endpoint("http://127.0.0.1:8091/base").unwrap();
        assert_eq!(endpoint.as_str(), "http://127.0.0.1:8091/embed");
        assert!(parse_loopback_endpoint("http://localhost:8091").is_err());
        assert!(parse_loopback_endpoint("http://192.0.2.1:8091").is_err());
        assert!(parse_loopback_endpoint("https://127.0.0.1:8091").is_err());
        assert!(parse_loopback_endpoint("http://127.0.0.1:8091/?x=1").is_err());
    }

    #[test]
    fn fake_or_wrong_response_contract_is_rejected() {
        let provider = HttpEmbeddingProvider::new("http://127.0.0.1:8091", "token").unwrap();
        let response = RemoteResponse {
            spec: RemoteSpec {
                name: REAL_MODEL_NAME.to_owned(),
                revision: REAL_MODEL_REVISION.to_owned(),
                dimensions: REAL_MODEL_DIMENSIONS,
                is_fake: true,
                unit: REAL_MODEL_UNIT.to_owned(),
            },
            kind: EmbeddingKind::Query,
            chunks: vec![],
        };
        assert_eq!(
            provider
                .validate_response(EmbeddingKind::Query, response)
                .unwrap_err(),
            ArchiveError::InvalidInput("embedding_spec_mismatch")
        );
    }

    #[test]
    fn response_requires_ordered_finite_unit_vectors() {
        let provider = HttpEmbeddingProvider::new("http://127.0.0.1:8091", "token").unwrap();
        let unit_vector = vec![1.0_f32; REAL_MODEL_DIMENSIONS];
        let norm = (REAL_MODEL_DIMENSIONS as f32).sqrt();
        let unit_vector = unit_vector.into_iter().map(|value| value / norm).collect();
        let response = RemoteResponse {
            spec: RemoteSpec {
                name: REAL_MODEL_NAME.to_owned(),
                revision: REAL_MODEL_REVISION.to_owned(),
                dimensions: REAL_MODEL_DIMENSIONS,
                is_fake: false,
                unit: REAL_MODEL_UNIT.to_owned(),
            },
            kind: EmbeddingKind::Passage,
            chunks: vec![RemoteChunk {
                index: 0,
                vector: unit_vector,
            }],
        };
        assert!(
            provider
                .validate_response(EmbeddingKind::Passage, response)
                .is_ok()
        );

        let bad = RemoteResponse {
            spec: RemoteSpec {
                name: REAL_MODEL_NAME.to_owned(),
                revision: REAL_MODEL_REVISION.to_owned(),
                dimensions: REAL_MODEL_DIMENSIONS,
                is_fake: false,
                unit: REAL_MODEL_UNIT.to_owned(),
            },
            kind: EmbeddingKind::Passage,
            chunks: vec![RemoteChunk {
                index: 1,
                vector: vec![1.0; REAL_MODEL_DIMENSIONS],
            }],
        };
        assert_eq!(
            provider
                .validate_response(EmbeddingKind::Passage, bad)
                .unwrap_err(),
            ArchiveError::InvalidInput("embedding_chunk_order")
        );
    }

    #[test]
    fn token_rejects_whitespace_and_missing_values() {
        assert!(validate_token("").is_err());
        assert!(validate_token("a b").is_err());
        assert!(validate_token("\n").is_err());
        assert!(validate_token("random-token").is_ok());
    }
}
