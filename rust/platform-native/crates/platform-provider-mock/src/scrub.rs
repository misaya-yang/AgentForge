//! Fail-closed secret scrubbing for recorded HTTP/SSE cassettes.
use crate::cassette::Cassette;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const REDACTED_MARKER: &str = "[REDACTED]";

const KNOWN_SECRET_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-auth-token",
    "x-goog-api-key",
    "x-dashscope-api-key",
    "cookie",
    "set-cookie",
    "x-tenant-secret",
];

const SAFE_HEADER_ALLOWLIST: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "anthropic-beta",
    "anthropic-version",
    "cache-control",
    "connection",
    "content-length",
    "content-type",
    "date",
    "host",
    "idempotency-key",
    "openai-beta",
    "openai-organization",
    "openai-project",
    "retry-after",
    "server",
    "traceparent",
    "tracestate",
    "transfer-encoding",
    "user-agent",
    "x-correlation-id",
    "x-ratelimit-limit-requests",
    "x-ratelimit-limit-tokens",
    "x-ratelimit-remaining-requests",
    "x-ratelimit-remaining-tokens",
    "x-ratelimit-reset-requests",
    "x-ratelimit-reset-tokens",
    "x-request-id",
    "x-stainless-lang",
    "x-stainless-os",
    "x-stainless-package-version",
];

const CREDENTIAL_HEADER_KEYWORDS: &[&str] = &[
    "auth",
    "cookie",
    "credential",
    "key",
    "password",
    "passwd",
    "secret",
    "session",
    "token",
];

const DEFAULT_SECRET_PATTERNS: &[&str] = &[
    r"(?i)Bearer\s+[A-Za-z0-9._\-+/=]{8,}",
    r"\bsk-[A-Za-z0-9_\-]{8,}\b",
    r"\bgh[pousr]_[A-Za-z0-9]{12,}\b",
    r"\bAIza[0-9A-Za-z_\-]{16,}\b",
    r"\bAKIA[0-9A-Z]{16}\b",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedactionError {
    UnhandledCredentialHeader(String),
    InvalidPattern(String),
    ResidualSecretDetected(String),
}

impl fmt::Display for RedactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnhandledCredentialHeader(name) => {
                write!(
                    f,
                    "fail-closed redaction: unhandled credential header '{name}'"
                )
            }
            Self::InvalidPattern(err) => {
                write!(
                    f,
                    "fail-closed redaction: invalid secret regex pattern: {err}"
                )
            }
            Self::ResidualSecretDetected(detail) => {
                write!(
                    f,
                    "fail-closed redaction: residual secret detected after scrubbing: {detail}"
                )
            }
        }
    }
}

impl std::error::Error for RedactionError {}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScrubConfig {
    /// Additional header names (case-insensitive) to redact explicitly.
    #[serde(default)]
    pub extra_secret_headers: Vec<String>,
    /// Additional regex patterns to redact in headers, bodies, and SSE chunks.
    #[serde(default)]
    pub extra_secret_patterns: Vec<String>,
    /// Exact literal secret values (e.g. tenant keys) that must be redacted and never survive.
    #[serde(default)]
    pub literal_secrets: Vec<String>,
}

impl ScrubConfig {
    pub fn with_literal_secret(mut self, secret: impl Into<String>) -> Self {
        let value = secret.into();
        if !value.is_empty() {
            self.literal_secrets.push(value);
        }
        self
    }

    pub fn with_extra_pattern(mut self, pattern: impl Into<String>) -> Self {
        self.extra_secret_patterns.push(pattern.into());
        self
    }

    pub fn with_extra_header(mut self, header: impl Into<String>) -> Self {
        self.extra_secret_headers.push(header.into());
        self
    }

    fn compile_patterns(&self) -> Result<Vec<Regex>, RedactionError> {
        let mut compiled = Vec::new();
        for pat in DEFAULT_SECRET_PATTERNS {
            compiled
                .push(Regex::new(pat).map_err(|e| RedactionError::InvalidPattern(e.to_string()))?);
        }
        for pat in &self.extra_secret_patterns {
            compiled
                .push(Regex::new(pat).map_err(|e| RedactionError::InvalidPattern(e.to_string()))?);
        }
        Ok(compiled)
    }

    fn secret_header_set(&self) -> BTreeSet<String> {
        let mut set: BTreeSet<String> = KNOWN_SECRET_HEADERS
            .iter()
            .map(|h| (*h).to_string())
            .collect();
        for h in &self.extra_secret_headers {
            set.insert(h.trim().to_ascii_lowercase());
        }
        set
    }
}

fn is_credential_like_header(lower_name: &str) -> bool {
    if SAFE_HEADER_ALLOWLIST.contains(&lower_name) {
        return false;
    }
    CREDENTIAL_HEADER_KEYWORDS
        .iter()
        .any(|kw| lower_name.contains(kw))
}

fn scrub_string(input: &str, patterns: &[Regex], literals: &[String]) -> String {
    let mut out = input.to_string();
    for literal in literals {
        if !literal.is_empty() && out.contains(literal.as_str()) {
            out = out.replace(literal.as_str(), REDACTED_MARKER);
        }
    }
    for regex in patterns {
        out = regex.replace_all(&out, REDACTED_MARKER).into_owned();
    }
    out
}

fn scrub_json_value(value: &mut Value, patterns: &[Regex], literals: &[String]) {
    match value {
        Value::String(s) => {
            *s = scrub_string(s, patterns, literals);
        }
        Value::Array(items) => {
            for item in items {
                scrub_json_value(item, patterns, literals);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let lower = k.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "api_key" | "apikey" | "secret" | "access_token" | "refresh_token" | "password"
                ) && v.is_string()
                {
                    *v = Value::String(REDACTED_MARKER.to_string());
                } else {
                    scrub_json_value(v, patterns, literals);
                }
            }
        }
        _ => {}
    }
}

fn scrub_headers(
    headers: &BTreeMap<String, String>,
    secret_headers: &BTreeSet<String>,
    patterns: &[Regex],
    literals: &[String],
) -> Result<BTreeMap<String, String>, RedactionError> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        let lower = k.trim().to_ascii_lowercase();
        if secret_headers.contains(&lower) {
            out.insert(lower, REDACTED_MARKER.to_string());
        } else if is_credential_like_header(&lower) {
            return Err(RedactionError::UnhandledCredentialHeader(lower));
        } else {
            out.insert(lower, scrub_string(v, patterns, literals));
        }
    }
    Ok(out)
}

/// Scrub a cassette in place and verify fail-closed that no secret patterns or literals remain.
pub fn scrub_cassette(
    cassette: &Cassette,
    config: &ScrubConfig,
) -> Result<Cassette, RedactionError> {
    let patterns = config.compile_patterns()?;
    let secret_headers = config.secret_header_set();
    let mut scrubbed = cassette.clone();

    for entry in &mut scrubbed.entries {
        entry.request.headers = scrub_headers(
            &entry.request.headers,
            &secret_headers,
            &patterns,
            &config.literal_secrets,
        )?;
        scrub_json_value(&mut entry.request.body, &patterns, &config.literal_secrets);

        entry.response.headers = scrub_headers(
            &entry.response.headers,
            &secret_headers,
            &patterns,
            &config.literal_secrets,
        )?;
        if let Some(body) = &mut entry.response.json_body {
            scrub_json_value(body, &patterns, &config.literal_secrets);
        }
        for chunk in &mut entry.response.sse_chunks {
            chunk.data = scrub_string(&chunk.data, &patterns, &config.literal_secrets);
        }
    }

    verify_clean_cassette(&scrubbed, config)?;
    Ok(scrubbed)
}

/// Verify that a serialized cassette contains no unhandled credential headers, secret patterns, or literals.
pub fn verify_clean_cassette(
    cassette: &Cassette,
    config: &ScrubConfig,
) -> Result<(), RedactionError> {
    let patterns = config.compile_patterns()?;
    let secret_headers = config.secret_header_set();

    for entry in &cassette.entries {
        for (headers, side) in [
            (&entry.request.headers, "request"),
            (&entry.response.headers, "response"),
        ] {
            for (k, v) in headers {
                let lower = k.trim().to_ascii_lowercase();
                if secret_headers.contains(&lower) {
                    if v != REDACTED_MARKER {
                        return Err(RedactionError::ResidualSecretDetected(format!(
                            "{side} header '{lower}' is not redacted"
                        )));
                    }
                } else if is_credential_like_header(&lower) {
                    return Err(RedactionError::UnhandledCredentialHeader(lower));
                }
            }
        }
    }

    let serialized = serde_json::to_string(cassette)
        .map_err(|e| RedactionError::ResidualSecretDetected(e.to_string()))?;

    for literal in &config.literal_secrets {
        if !literal.is_empty() && serialized.contains(literal.as_str()) {
            return Err(RedactionError::ResidualSecretDetected(
                "configured literal secret found in serialized cassette".into(),
            ));
        }
    }

    for regex in &patterns {
        if let Some(m) = regex.find(&serialized) {
            return Err(RedactionError::ResidualSecretDetected(format!(
                "pattern '{}' matched '{}'",
                regex.as_str(),
                &m.as_str()[..m.as_str().len().min(12)]
            )));
        }
    }

    Ok(())
}
