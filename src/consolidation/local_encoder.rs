//! Offline vector projection. Only a pinned, systemd-owned local socket may receive text.
use super::{Redactor, transport};
use agent_memory_core::embedding::Provider;
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::path::Path;

const SOCKET: &str = "/run/agent-memory-encoder/encoder.sock";
const MODEL: &str = "multilingual-e5-small-q8-v1";

/// A Unix provider never falls back to HTTP, even if its local settings are invalid.
pub(super) fn local(provider: &Provider) -> bool {
    provider.base_url.starts_with("unix:")
}

/// Use only the system socket, with the dimension and model from the pinned installation.
pub(super) fn verify(provider: &Provider) -> Result<()> {
    ensure!(
        provider.base_url == format!("unix://{SOCKET}")
            && provider.host == "localhost"
            && provider.model == MODEL
            && provider.dimensions == 384,
        "unsupported offline encoder"
    );
    Ok(())
}

/// The offline encoder takes redacted Unicode passages or a single query.
pub(super) fn encode(provider: &Provider, texts: &[String], kind: &str) -> Result<Vec<Vec<f32>>> {
    verify(provider)?;
    ensure!((1..=32).contains(&texts.len()), "invalid batch size");
    let payload = json!({"model":MODEL,"kind":kind,"texts":texts});
    let answer = transport::request(Path::new(SOCKET), 0, &payload)?;
    let vectors: Vec<Vec<f32>> = serde_json::from_value(answer)?;
    ensure!(vectors.len() == texts.len(), "incomplete encoder response");
    for vector in &vectors {
        ensure!(
            vector.len() == provider.dimensions,
            "invalid encoder dimension"
        );
        agent_memory_core::embedding::validate(vector)?;
    }
    Ok(vectors)
}

/// Queries use the same redaction policy as stored passages, with a different E5 prefix.
pub(super) fn query(provider: &Provider, input: &str) -> Result<Vec<f32>> {
    ensure!(
        !input.trim().is_empty() && input.len() <= 1024,
        "invalid semantic query"
    );
    encode(provider, &[Redactor::with_key(None)?.text(input)], "query")?
        .pop()
        .context("missing query vector")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_substitute_endpoints() -> Result<()> {
        let mut provider = Provider {
            base_url: format!("unix://{SOCKET}"),
            host: "localhost".into(),
            model: MODEL.into(),
            dimensions: 384,
        };
        verify(&provider)?;
        provider.base_url.push_str(".other");
        assert!(local(&provider) && verify(&provider).is_err());
        Ok(())
    }
}
