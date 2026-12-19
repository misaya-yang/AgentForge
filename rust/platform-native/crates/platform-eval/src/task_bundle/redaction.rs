//! Defensive credential redaction matching `platform-gateway-eval`'s `eval_export.rs`.

use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;

struct RedactionPatterns {
    auth_bearer: Regex,
    bearer: Regex,
    kv_secret: Regex,
    url_userinfo: Regex,
}

fn patterns() -> &'static RedactionPatterns {
    static PATTERNS: OnceLock<RedactionPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| RedactionPatterns {
        auth_bearer: Regex::new(r"(?i)(authorization\s*[:=]\s*bearer\s+)[^\s,;]+")
            .expect("valid auth bearer regex"),
        bearer: Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._~+/=-]+").expect("valid bearer regex"),
        kv_secret: Regex::new(
            r"(?i)\b(x[_-]?api[_-]?key|api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|token|password|secret|set[_-]?cookie|cookie)\b\s*[:=]\s*[^,\s;&]+",
        )
        .expect("valid kv secret regex"),
        url_userinfo: Regex::new(r"(?i)(://[^:\s/@]+:)[^@\s/]+(@)")
            .expect("valid url userinfo regex"),
    })
}

/// Scrub bearer tokens, API keys, passwords, secrets, cookies, and URL userinfo from text.
pub fn redact_text(value: &str) -> String {
    let p = patterns();
    let s = p.auth_bearer.replace_all(value, "${1}[redacted]");
    let s = p.bearer.replace_all(&s, "${1}[redacted]");
    let s = p.kv_secret.replace_all(&s, "${1}=[redacted]");
    p.url_userinfo
        .replace_all(&s, "${1}[redacted]${2}")
        .into_owned()
}

/// Recursively scrub sensitive keys and secret-bearing string values from JSON.
pub fn safe_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, val)| {
                    let normalized = key.to_lowercase().replace(['-', '.'], "_");
                    let sensitive = matches!(
                        normalized.as_str(),
                        "authorization"
                            | "cookie"
                            | "set_cookie"
                            | "api_key"
                            | "apikey"
                            | "x_api_key"
                            | "secret"
                            | "password"
                            | "token"
                            | "access_token"
                            | "refresh_token"
                            | "id_token"
                            | "auth_token"
                            | "bearer_token"
                    ) || (normalized.ends_with("_token")
                        && !normalized.ends_with("_tokens"));
                    (
                        key.clone(),
                        if sensitive {
                            json!("[redacted]")
                        } else {
                            safe_value(val)
                        },
                    )
                })
                .collect::<Map<_, _>>(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(safe_value).collect()),
        Value::String(text) => Value::String(redact_text(text)),
        _ => value.clone(),
    }
}
