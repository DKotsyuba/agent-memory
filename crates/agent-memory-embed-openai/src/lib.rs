//! OpenAI-compatible embedding transport and response validation.

mod rate;

use std::{io::Read, thread, time::Duration};

use agent_memory_core::{
    chunk::prefix,
    embedding::{Embedder, Embeddings, Provider, from_blob, validate},
    redact::Redactor,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{StatusCode, blocking::Client, header::HeaderValue, redirect::Policy};
use serde::Deserialize;

const BATCH: usize = 160;
const INPUT_BYTES: usize = 4096;
const MAX_RESPONSE: u64 = 6 * 1024 * 1024;

/// Reuse negotiated HTTP/2 sessions across the workspace's reader lanes. The
/// provider and its credential are still attached to each request independently.
fn pooled_transport() -> Result<Client> {
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let built = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(20))
        .pool_idle_timeout(Duration::from_secs(180))
        .tcp_keepalive(Duration::from_secs(30))
        .build()?;
    Ok(CLIENT.get_or_init(|| built).clone())
}

/// OpenAI embedding service using only the fixed verified HTTPS endpoint.
pub struct OpenAi<'a> {
    client: Client,
    provider: Provider,
    auth: HeaderValue,
    redactor: &'a Redactor,
    rate: rate::RateGate,
}

impl<'a> OpenAi<'a> {
    /// Prepare a persistent, redirect-disabled client if the key is available.
    pub fn new(provider: Provider, redactor: &'a Redactor) -> Result<Option<Self>> {
        let Some(key) = redactor.key() else {
            return Ok(None);
        };
        let url = reqwest::Url::parse(&provider.base_url).context("invalid embedding base URL")?;
        let loopback = url
            .host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|ip| ip.is_loopback());
        ensure!(
            url.host_str() == Some(&provider.host)
                && (url.scheme() == "https" || (url.scheme() == "http" && loopback))
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "embedding endpoint must use HTTPS or literal loopback HTTP and omit embedded credentials"
        );
        let mut auth = HeaderValue::from_str(&format!("Bearer {key}"))
            .context("invalid embedding key format")?;
        auth.set_sensitive(true);
        let client = pooled_transport()?;
        Ok(Some(Self {
            client,
            provider,
            auth,
            redactor,
            rate: rate::RateGate::new(),
        }))
    }
}

impl Embedder for OpenAi<'_> {
    fn provider(&self) -> &Provider {
        &self.provider
    }

    fn batch_size(&self) -> usize {
        BATCH
    }

    fn estimated_usd(&self, tokens: u64) -> Option<f64> {
        (self.provider.base_url == "https://api.openai.com/v1"
            && self.provider.model == "text-embedding-3-small")
            .then_some(tokens as f64 * 0.02 / 1_000_000.0)
    }

    fn embed(&self, texts: &[String]) -> Result<Embeddings> {
        ensure!(
            !texts.is_empty() && texts.len() <= BATCH,
            "invalid embedding batch length"
        );
        let inputs: Vec<_> = texts.iter().map(|text| self.redactor.text(text)).collect();
        let inputs: Vec<_> = inputs
            .iter()
            .map(|text| prefix(text.trim(), INPUT_BYTES))
            .collect();
        ensure!(
            inputs.iter().all(|text| !text.is_empty()),
            "embedding inputs must be nonempty"
        );
        let format = if self.provider.base_url == "https://api.openai.com/v1" {
            "base64"
        } else {
            "float"
        };
        let body = serde_json::json!({"model":self.provider.model, "input":inputs,
            "dimensions":self.provider.dimensions, "encoding_format":format});
        let endpoint = format!("{}/embeddings", self.provider.base_url);
        let indexing = inputs.len() > 1;
        let input_bytes = inputs.iter().map(|text| text.len()).sum();
        let retries = if indexing { 8 } else { 1 };
        let mut attempt = 0;
        loop {
            if indexing {
                self.rate.admit(input_bytes);
            }
            let response = self
                .client
                .post(&endpoint)
                .header(reqwest::header::AUTHORIZATION, self.auth.clone())
                .json(&body)
                .send();
            let delay = match response {
                Ok(response) if response.status().is_success() => {
                    let headers = response.headers().clone();
                    let mut bytes = Vec::new();
                    response
                        .take(MAX_RESPONSE + 1)
                        .read_to_end(&mut bytes)
                        .context("read embedding response")?;
                    ensure!(
                        bytes.len() as u64 <= MAX_RESPONSE,
                        "embedding response exceeds size limit"
                    );
                    let result = decode(&bytes, inputs.len(), &self.provider)?;
                    if indexing {
                        self.rate.observe(&headers, input_bytes, result.tokens);
                    }
                    return Ok(result);
                }
                Ok(response)
                    if attempt < retries && response.status() == StatusCode::TOO_MANY_REQUESTS =>
                {
                    let delay = rate_limit_delay(response.headers(), attempt, indexing);
                    if indexing {
                        self.rate.cooldown(delay);
                        Duration::ZERO
                    } else {
                        delay
                    }
                }
                Ok(response) if attempt < retries && response.status().is_server_error() => {
                    Duration::from_millis((500_u64 << attempt).min(15_000))
                }
                Ok(response) => bail!("embedding provider returned HTTP {}", response.status()),
                Err(error) if attempt >= retries || !(error.is_timeout() || error.is_connect()) => {
                    return Err(error).context("embedding provider transport failed");
                }
                Err(_) => Duration::from_millis((500_u64 << attempt).min(15_000)),
            };
            attempt += 1;
            thread::sleep(delay);
        }
    }
}

/// Honor the provider's retry guidance within separate indexing and interactive budgets.
fn rate_limit_delay(
    headers: &reqwest::header::HeaderMap,
    attempt: u32,
    indexing: bool,
) -> Duration {
    let seconds = rate::header(headers, "retry-after")
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0);
    if !indexing {
        return Duration::from_secs_f64(seconds.unwrap_or(0.5).clamp(0.25, 1.0));
    }
    let reset = rate::header(headers, "x-ratelimit-reset-tokens")
        .and_then(rate::reset)
        .unwrap_or_default();
    let seconds = seconds
        .unwrap_or_default()
        .max(reset)
        .max((2_u64 << attempt) as f64);
    Duration::from_secs_f64(seconds.min(60.0))
}

/// Public API response fields required to map vectors and account for usage.
#[derive(Deserialize)]
struct Response {
    model: String,
    data: Vec<Row>,
    usage: Usage,
}

/// One vector with a zero-based request index.
#[derive(Deserialize)]
struct Row {
    index: usize,
    embedding: Encoded,
}

/// OpenAI returns base64, while compatible providers can return a JSON float array.
#[derive(Deserialize)]
#[serde(untagged)]
enum Encoded {
    Base64(String),
    Float(Vec<f32>),
}

/// Provider-reported tokens in a complete batch.
#[derive(Deserialize)]
struct Usage {
    total_tokens: u64,
}

/// Check response order, dimensions, and values before returning model vectors.
fn decode(bytes: &[u8], count: usize, provider: &Provider) -> Result<Embeddings> {
    let mut response: Response = serde_json::from_slice(bytes).map_err(|error| {
        anyhow::anyhow!(
            "invalid embedding response at line {}, column {}",
            error.line(),
            error.column()
        )
    })?;
    ensure!(
        response.model == provider.model && response.data.len() == count,
        "embedding response model or count mismatch"
    );
    response.data.sort_unstable_by_key(|row| row.index);
    let mut vectors = Vec::with_capacity(count);
    for (index, row) in response.data.into_iter().enumerate() {
        ensure!(
            row.index == index,
            "embedding response indices do not match request"
        );
        let vector = match row.embedding {
            Encoded::Base64(value) => from_blob(
                &STANDARD
                    .decode(value)
                    .map_err(|_| anyhow::anyhow!("invalid base64 embedding"))?,
            )?,
            Encoded::Float(vector) => vector,
        };
        ensure!(
            vector.len() == provider.dimensions,
            "embedding response dimensions do not match configuration"
        );
        validate(&vector)?;
        vectors.push(vector);
    }
    Ok(Embeddings {
        vectors,
        tokens: response.usage.total_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Respect Retry-After while bounding interactive wait and handling malformed headers.
    #[test]
    fn bounded_rate_limit_delays() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, HeaderValue::from_static("30"));
        assert_eq!(rate_limit_delay(&headers, 0, true), Duration::from_secs(30));
        assert_eq!(rate_limit_delay(&headers, 0, false), Duration::from_secs(1));
        headers.insert(
            reqwest::header::RETRY_AFTER,
            HeaderValue::from_static("NaN"),
        );
        assert_eq!(rate_limit_delay(&headers, 3, true), Duration::from_secs(16));
    }

    /// Validate reordered batches and reject invalid vector values and duplicate indices.
    #[test]
    fn response_indices_and_floats() -> Result<()> {
        let vector = |value: f32| STANDARD.encode(value.to_le_bytes());
        let mut data = serde_json::json!({
            "model":"demo","usage":{"total_tokens":12},
            "data":[{"index":1,"embedding":vector(2.0)},{"index":0,"embedding":vector(1.0)}]
        });
        let provider = Provider {
            base_url: "https://example.test/v1".into(),
            host: "example.test".into(),
            model: "demo".into(),
            dimensions: 1,
        };
        let result = decode(&serde_json::to_vec(&data)?, 2, &provider)?;
        assert_eq!(result.vectors, [vec![1.0], vec![2.0]]);
        assert_eq!(result.tokens, 12);
        data["data"][0]["index"] = 0.into();
        assert!(decode(&serde_json::to_vec(&data)?, 2, &provider).is_err());
        assert!(from_blob(&f32::NAN.to_le_bytes()).is_err());
        assert!(from_blob(&[0; 4]).is_err());
        Ok(())
    }
}
