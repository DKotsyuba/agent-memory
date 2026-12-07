//! Provider-independent embedding and fingerprint contracts.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Pluggable encoder used for both indexing and query search.
pub trait Embedder: Sync {
    /// Identify compatible vectors in the store.
    fn provider(&self) -> &Provider;
    /// Preferred maximum number of inputs in a batch.
    fn batch_size(&self) -> usize;
    /// Estimated cost of successful requests, when the provider has a known price.
    fn estimated_usd(&self, _tokens: u64) -> Option<f64> {
        None
    }
    /// Return one validated vector per input, in input order.
    fn embed(&self, texts: &[String]) -> Result<Embeddings>;
}

/// Validated vectors plus provider-reported input usage.
pub struct Embeddings {
    /// One vector per input, in request order.
    pub vectors: Vec<Vec<f32>>,
    /// Provider-reported input usage.
    pub tokens: u64,
}

/// Nonsecret, normalized provider identity recorded with the fingerprint and vector rows.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Provider {
    /// Normalized provider base URL without credentials.
    pub base_url: String,
    /// Provider hostname or IP address.
    pub host: String,
    /// Provider model identifier.
    pub model: String,
    /// Expected vector width.
    pub dimensions: usize,
}

/// Decode little-endian f32 values, rejecting invalid dimensions and zero/nonfinite data.
pub fn from_blob(bytes: &[u8]) -> Result<Vec<f32>> {
    let (floats, remainder) = bytes.as_chunks::<4>();
    ensure!(
        remainder.is_empty() && (1..=4096).contains(&floats.len()),
        "invalid embedding blob length"
    );
    let values: Vec<_> = floats
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect();
    validate(&values)?;
    Ok(values)
}

/// Require a usable vector before storing or comparing it.
pub fn validate(values: &[f32]) -> Result<()> {
    ensure!(
        values.iter().all(|value| value.is_finite()) && values.iter().any(|value| *value != 0.0),
        "embedding contains invalid values"
    );
    Ok(())
}

/// Fixed-text probe used to detect provider drift.
pub const PROBE: &str = "agent-memory embedding probe v1";

/// Model and its fixed-text embedding, which detects drift even under an unchanged alias.
#[derive(Debug, Serialize, Deserialize)]
pub struct Fingerprint {
    /// Provider identity used for the fixed probe.
    pub provider: Provider,
    /// Raw fixed-probe embedding used for drift checks.
    pub vector: Vec<f32>,
}

impl Fingerprint {
    /// Encode the fixed probe once for a build or search session.
    pub fn sample(client: &dyn Embedder) -> Result<(Self, u64)> {
        let response = client.embed(&[PROBE.into()])?;
        ensure!(
            response.vectors.len() == 1,
            "embedding probe returned the wrong number of vectors"
        );
        let vector = response
            .vectors
            .into_iter()
            .next()
            .context("missing embedding probe")?;
        ensure!(
            vector.len() == client.provider().dimensions,
            "embedding probe has the wrong dimensions"
        );
        validate(&vector)?;
        Ok((
            Self {
                provider: client.provider().clone(),
                vector,
            },
            response.tokens,
        ))
    }

    /// Derive the row tag from model configuration and the exact build probe.
    pub fn model_id(&self) -> Result<String> {
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&self.provider)?);
        for value in &self.vector {
            hash.update(value.to_le_bytes());
        }
        Ok(format!("{:x}", hash.finalize()))
    }

    /// Require the same provider/model/dimensions and cosine of at least 0.999.
    pub fn matches(&self, current: &Self) -> bool {
        if self.provider != current.provider
            || self.vector.len() != self.provider.dimensions
            || self.vector.len() != current.vector.len()
        {
            return false;
        }
        let (dot, norm_a, norm_b) = self.vector.iter().zip(&current.vector).fold(
            (0.0_f64, 0.0_f64, 0.0_f64),
            |(dot, aa, bb), (&a, &b)| {
                let (a, b) = (f64::from(a), f64::from(b));
                (dot + a * b, aa + a * a, bb + b * b)
            },
        );
        dot / (norm_a * norm_b).sqrt() >= 0.999
    }
}
