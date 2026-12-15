//! Shared credential filtering for storage, API input, and source display.

use anyhow::Result;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

/// Credential patterns shared by every [`Redactor`]; they never depend on the exact key.
const SECRET_PATTERN: &str = concat!(
    r#"(?i)-----BEGIN [^-\r\n]*PRIVATE KEY-----[^\S\r\n]*[\s\S]*?(?:-----END [^-\r\n]*PRIVATE KEY-----|\z)"#,
    r#"|(?P<header>\b(?:OTEL_EXPORTER_OTLP(?:_[A-Z]+)?_HEADERS|Authorization|Proxy-Authorization|X-Api-Key)['"]?[ \t]*[:=][ \t]*)[^\r\n]+"#,
    r#"|\bBearer[ \t]+[A-Za-z0-9_./+~=-]+"#,
    r#"|\b(?:sk-[\w-]{8,}|gh[pousr]_[\w]{12,}|github_pat_[\w]{12,}|xox[baprs]-[\w-]{8,}|(?:AKIA|ASIA)[A-Z0-9]{16})\b"#,
    r#"|\beyJ[\w-]{10,}\.eyJ[\w-]{10,}\.[\w-]{10,}"#,
    r#"|\b[a-z][a-z0-9+.-]*://[^\s/:@]+:[^\s/@]+@"#,
    r#"|(?P<label>\b[\w.-]*(?:key|token|password|passwd|secret|credential)['"]?[ \t]*[:=][ \t]*)"#,
    r#"(?:"[^"\r\n]*"|'[^'\r\n]*'|[A-Za-z0-9_./+~=%-]{8,})"#,
);

/// The pattern compiled once per process. Cloning a `Regex` shares its compiled program, so
/// every [`Redactor`] reuses it; a compile failure is reported by each fallible construction.
static SECRET: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| Regex::new(SECRET_PATTERN));

/// Compiled credential patterns plus the exact configured credential, when available.
///
/// The patterns are shared between instances; only the exact credential is owned per instance.
pub struct Redactor {
    secret: Regex,
    api_key: Option<String>,
}

impl Redactor {
    /// Reuse the compiled patterns with an optional instance-specific credential.
    pub fn with_key(api_key: Option<String>) -> Result<Self> {
        Ok(Self {
            secret: SECRET.clone()?,
            api_key,
        })
    }

    /// Borrow the credential for the fixed OpenAI endpoint.
    pub fn key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    /// Identify the redaction policy for private cached source.
    pub(crate) fn source_tag(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(b"agent-memory/source-redaction/v2\0");
        if let Some(key) = self.key() {
            digest.update(key.as_bytes());
        }
        format!("{:x}", digest.finalize())
    }

    /// Remove recognized secrets while preserving source line numbering.
    pub fn text(&self, input: &str) -> String {
        let input = match &self.api_key {
            Some(key) if input.contains(key) => {
                std::borrow::Cow::Owned(input.replace(key, "[REDACTED]"))
            }
            _ => std::borrow::Cow::Borrowed(input),
        };
        self.secret
            .replace_all(&input, |matches: &regex::Captures<'_>| {
                let label = matches
                    .name("label")
                    .or_else(|| matches.name("header"))
                    .map_or("", |m| m.as_str());
                let lines = matches[0].matches('\n').count();
                format!("{label}[REDACTED]{}", "\n".repeat(lines))
            })
            .chars()
            .map(|ch| {
                if ch.is_control() && !matches!(ch, '\n' | '\t' | '\r') {
                    '\u{fffd}'
                } else {
                    ch
                }
            })
            .collect()
    }
}

/// Keep substantial source content while skipping known secret and held-out paths.
pub fn eligible(path: &str) -> bool {
    if !crate::reference::valid_path(path) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    !lower.split('/').any(|part| {
        let stem = part.split('.').next().unwrap_or(part);
        part == ".env"
            || [".env.", ".env-", ".env_"]
                .iter()
                .any(|prefix| part.starts_with(prefix))
            || part.contains("answer_key")
            || part.contains("answer-key")
            || matches!(
                stem,
                "secrets" | "secret" | "credentials" | "credential" | "trial2" | "trial3"
            )
            || matches!(
                part,
                ".git"
                    | ".agent-memory"
                    | ".aws"
                    | ".ssh"
                    | "id_rsa"
                    | "id_ed25519"
                    | ".netrc"
                    | ".npmrc"
                    | ".pypirc"
            )
            || [".key", ".pem", ".p12", ".pfx", ".kdbx"]
                .iter()
                .any(|suffix| part.ends_with(suffix))
    })
}

/// Keep literal secret matches out of identifiers whose spelling must remain exact.
pub fn safe_identifier(redactor: &Redactor, value: &str) -> bool {
    !redactor
        .key()
        .is_some_and(|key| key != "[REDACTED]" && value.contains(key))
        && !redactor.secret.is_match(value)
        && !value
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t' | '\r'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Redact short, quoted, encoded, and nonstandard header values in conversation text.
    #[test]
    fn conversation_headers() -> Result<()> {
        let filter = Redactor::with_key(None)?;
        let input = concat!(
            "Use histogram timings.\n",
            "OTEL_EXPORTER_OTLP_HEADERS=Authorization=Basic%20abc,x-custom=xy\n",
            "export OTEL_EXPORTER_OTLP_TRACES_HEADERS='x-provider=shared-cred,x-other=zzz'\n",
            "{\"Authorization\":\"ApiToken opaque-value\",\"X-Api-Key\":\"ab1\"}\n",
            "Proxy-Authorization: Digest abcdef\n",
            "Keep accepted proposals.",
        );
        let safe = filter.text(input);
        for secret in [
            "Basic%20abc",
            "x-custom=xy",
            "shared-cred",
            "x-other=zzz",
            "opaque-value",
            "ab1",
            "Digest abcdef",
        ] {
            assert!(!safe.contains(secret));
        }
        assert_eq!(safe.lines().count(), input.lines().count());
        assert!(safe.starts_with("Use histogram timings."));
        assert!(safe.ends_with("Keep accepted proposals."));
        Ok(())
    }

    /// Sharing the compiled patterns must not share exact credentials between instances.
    #[test]
    fn exact_keys_stay_isolated() -> Result<()> {
        let first = Redactor::with_key(Some("first-exact-value".into()))?;
        let second = Redactor::with_key(Some("second-exact-value".into()))?;
        let keyless = Redactor::with_key(None)?;
        let text = "first-exact-value second-exact-value\nAuthorization: Bearer tok\n";

        assert_eq!(
            first.text(text),
            "[REDACTED] second-exact-value\nAuthorization: [REDACTED]\n"
        );
        assert_eq!(
            second.text(text),
            "first-exact-value [REDACTED]\nAuthorization: [REDACTED]\n"
        );
        assert_eq!(
            keyless.text(text),
            "first-exact-value second-exact-value\nAuthorization: [REDACTED]\n"
        );
        assert_eq!(first.key(), Some("first-exact-value"));
        assert_eq!(keyless.key(), None);
        assert!(safe_identifier(&first, "second-exact-value"));
        assert!(!safe_identifier(&first, "first-exact-value"));
        Ok(())
    }

    /// Cover inline, provider-specific, and multiline credentials before chunking.
    #[test]
    fn credentials_and_paths() -> Result<()> {
        let filter = Redactor::with_key(Some("configured-value".into()))?;
        let text = concat!(
            "Authorization: Bearer tok\n",
            "api_key = \"test value with spaces\"\nsk-synthetic12345678\n",
            "-----BEGIN RSA PRIVATE KEY-----\nbody\n-----END RSA PRIVATE KEY-----\n",
            "https://user:pass@example.com\nconfigured-value\nnormal\n"
        );
        let filtered = filter.text(text);
        assert_eq!(text.lines().count(), filtered.lines().count());
        for secret in [
            "Bearer tok",
            "test value",
            "synthetic12345678",
            "body",
            "user:pass",
            "configured-value",
        ] {
            assert!(!filtered.contains(secret));
        }
        assert!(filtered.ends_with("normal\n"));
        for path in [
            "docs/.env.local.md",
            ".aws/README.md",
            "secret.md",
            "src/answer_key.rs",
            "key.pem",
        ] {
            assert!(!eligible(path), "{path}");
        }
        assert!(eligible("docs/key rotation.md"));
        Ok(())
    }
}
