use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{ArchiveError, MAX_TEXT_CHARS, normalize_message_text};

/// Metadata identifying an embedding space.  A model name/revision/dimension
/// tuple is part of the data contract so vectors from different spaces are
/// never silently mixed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelSpec {
    pub name: String,
    pub revision: String,
    pub dimensions: usize,
    pub is_fake: bool,
}

/// Prefix semantics expected by asymmetric retrieval models.  A query and a
/// stored passage are intentionally distinct inputs even when they contain
/// the same text.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EmbeddingKind {
    Query,
    Passage,
}

/// One ordered vector produced for a request.  Long passages may be split
/// into multiple bounded chunks; the index is part of the result so callers
/// cannot silently discard the tail.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EmbeddingChunk {
    pub index: usize,
    pub vector: Vec<f32>,
}

impl EmbeddingChunk {
    pub fn validate(&self, spec: &ModelSpec) -> Result<(), ArchiveError> {
        validate_embedding_for_spec(&self.vector, spec)
    }
}

impl ModelSpec {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.name.trim().is_empty() || self.revision.trim().is_empty() {
            return Err(ArchiveError::InvalidInput("invalid_model_spec"));
        }
        if self.dimensions == 0 || self.dimensions > 16_384 {
            return Err(ArchiveError::InvalidInput("invalid_embedding_dimensions"));
        }
        Ok(())
    }
}

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    fn spec(&self) -> ModelSpec;

    /// Whether this provider is configured and safe to use for semantic
    /// retrieval.  A false default prevents a provider from becoming ready by
    /// merely implementing the legacy single-vector method.
    fn readiness(&self) -> bool {
        false
    }

    /// Check the live provider boundary before semantic search or readiness
    /// reporting.  A provider may be configured correctly while its local
    /// runtime is stopped, so configuration-only `readiness()` is not enough
    /// for a production semantic path.
    async fn health_check(&self) -> Result<(), ArchiveError> {
        if self.readiness() {
            Ok(())
        } else {
            Err(ArchiveError::Unavailable)
        }
    }

    /// Embed a stored passage using the provider's passage semantics.  This is
    /// the compatibility method used by the existing one-vector worker path.
    async fn embed(&self, text: &str) -> Result<Vec<f32>, ArchiveError>;

    /// Embed a query using the provider's query semantics.  Asymmetric models
    /// should override this (or `embed_kind`) so a query prefix is not lost.
    async fn embed_query(&self, text: &str) -> Result<Vec<f32>, ArchiveError> {
        self.embed_kind(EmbeddingKind::Query, text).await
    }

    /// Embed a query or passage with the provider's corresponding semantics.
    /// Existing fake providers inherit the old single-text behavior, while a
    /// real provider can override this to preserve asymmetric model input.
    async fn embed_kind(&self, kind: EmbeddingKind, text: &str) -> Result<Vec<f32>, ArchiveError> {
        let _ = kind;
        self.embed(text).await
    }

    /// Return all ordered passage chunks for a request.  The default is one
    /// chunk; providers that split long passages must override this method
    /// rather than dropping chunks through the legacy `embed` method.
    async fn embed_chunks(&self, text: &str) -> Result<Vec<EmbeddingChunk>, ArchiveError> {
        self.embed_kind_chunks(EmbeddingKind::Passage, text).await
    }

    /// Generic chunking hook for providers that need query/passage-specific
    /// handling.  Store/worker code normally calls `embed_chunks` for passages
    /// and `embed_query` for queries.
    async fn embed_kind_chunks(
        &self,
        kind: EmbeddingKind,
        text: &str,
    ) -> Result<Vec<EmbeddingChunk>, ArchiveError> {
        Ok(vec![EmbeddingChunk {
            index: 0,
            vector: self.embed_kind(kind, text).await?,
        }])
    }
}

/// A deterministic, local-only provider for D0 tests.  It is deliberately
/// marked `is_fake = true`; adapters must not report semantic search as
/// production-ready merely because this provider returns vectors.
#[derive(Clone, Debug)]
pub struct FakeEmbeddingProvider {
    spec: ModelSpec,
}

impl FakeEmbeddingProvider {
    pub fn new(dimensions: usize) -> Self {
        // Keep `new` convenient for test setup.  `embed` validation and
        // `try_new` reject an invalid zero dimension instead of silently
        // changing configuration supplied by a caller.
        Self {
            spec: ModelSpec {
                name: "slacklogger-fake".to_owned(),
                revision: "d0-v1".to_owned(),
                dimensions,
                is_fake: true,
            },
        }
    }

    pub fn with_spec(spec: ModelSpec) -> Result<Self, ArchiveError> {
        spec.validate()?;
        if !spec.is_fake {
            return Err(ArchiveError::InvalidInput(
                "fake_provider_requires_fake_spec",
            ));
        }
        Ok(Self { spec })
    }

    pub fn try_new(dimensions: usize) -> Result<Self, ArchiveError> {
        Self::with_spec(ModelSpec {
            name: "slacklogger-fake".to_owned(),
            revision: "d0-v1".to_owned(),
            dimensions,
            is_fake: true,
        })
    }

    pub fn dimensions(&self) -> usize {
        self.spec.dimensions
    }

    pub fn spec(&self) -> ModelSpec {
        self.spec.clone()
    }

    pub async fn embed(&self, text: &str) -> Result<Vec<f32>, ArchiveError> {
        self.embed_sync(text)
    }

    /// Synchronous helper useful in non-async unit tests and fixture builders.
    pub fn embed_sync(&self, text: &str) -> Result<Vec<f32>, ArchiveError> {
        self.spec.validate()?;
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(ArchiveError::InvalidInput("embedding_text_too_long"));
        }
        let text = normalize_message_text(text)?;
        let mut vector = Vec::with_capacity(self.spec.dimensions);
        let mut block_index = 0u64;
        while vector.len() < self.spec.dimensions {
            let mut hasher = Sha256::new();
            hasher.update(b"slacklogger.fake.embedding.d0.v1");
            hasher.update((text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
            hasher.update(block_index.to_le_bytes());
            let digest = hasher.finalize();
            let digest: &[u8] = digest.as_ref();
            let (chunks, remainder) = digest.as_chunks::<4>();
            debug_assert!(remainder.is_empty());
            for chunk in chunks {
                if vector.len() == self.spec.dimensions {
                    break;
                }
                let raw = u32::from_le_bytes(*chunk);
                let centered = (raw as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32;
                vector.push(centered);
            }
            block_index = block_index.checked_add(1).ok_or(ArchiveError::Internal)?;
        }

        // Hash output is overwhelmingly nonzero, but retain a deterministic
        // fallback for the mathematically possible all-zero vector.
        let norm = vector
            .iter()
            .map(|value| f64::from(*value) * f64::from(*value))
            .sum::<f64>()
            .sqrt();
        if !norm.is_finite() || norm == 0.0 {
            return Err(ArchiveError::Internal);
        }
        for value in &mut vector {
            *value = (f64::from(*value) / norm) as f32;
        }
        validate_embedding(&vector, self.spec.dimensions)?;
        Ok(vector)
    }
}

impl Default for FakeEmbeddingProvider {
    fn default() -> Self {
        Self::new(32)
    }
}

#[async_trait]
impl EmbeddingProvider for FakeEmbeddingProvider {
    fn spec(&self) -> ModelSpec {
        self.spec.clone()
    }

    async fn embed(&self, text: &str) -> Result<Vec<f32>, ArchiveError> {
        self.embed_sync(text)
    }
}

/// Validate vector dimensions, finite values, nonzero norm, and the unit norm
/// promised by the D0 fake provider.  The tolerance accommodates f32 storage
/// after normalization while still rejecting accidental unnormalized vectors.
pub fn validate_embedding(vector: &[f32], dimensions: usize) -> Result<(), ArchiveError> {
    if dimensions == 0 || vector.len() != dimensions {
        return Err(ArchiveError::InvalidInput("embedding_dimension_mismatch"));
    }
    if vector.iter().any(|value| !value.is_finite()) {
        return Err(ArchiveError::InvalidInput("non_finite_embedding"));
    }
    let norm = vector
        .iter()
        .map(|value| f64::from(*value) * f64::from(*value))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || norm <= f64::EPSILON {
        return Err(ArchiveError::InvalidInput("zero_embedding"));
    }
    if (norm - 1.0).abs() > 0.001 {
        return Err(ArchiveError::InvalidInput("non_unit_embedding"));
    }
    Ok(())
}

pub fn validate_embedding_for_spec(vector: &[f32], spec: &ModelSpec) -> Result<(), ArchiveError> {
    spec.validate()?;
    validate_embedding(vector, spec.dimensions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fake_embedding_is_deterministic_finite_and_unit() {
        let provider = FakeEmbeddingProvider::new(17);
        let first = provider.embed("合成メッセージ").await.unwrap();
        let second = provider.embed("合成メッセージ").await.unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 17);
        assert!(first.iter().all(|value| value.is_finite()));
        validate_embedding(&first, 17).unwrap();
        assert!(provider.spec().is_fake);
        assert!(!provider.readiness());
    }

    #[test]
    fn validation_rejects_bad_dimensions_nan_and_non_unit_values() {
        assert!(validate_embedding(&[1.0, 0.0], 3).is_err());
        assert!(validate_embedding(&[f32::NAN], 1).is_err());
        assert!(validate_embedding(&[2.0], 1).is_err());
        assert!(FakeEmbeddingProvider::try_new(0).is_err());
    }
}
