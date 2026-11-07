//! C2 §2 failure text (via-8w4): what an adapter keeps of a vendor error.
//! A vendor's error text can echo a secret (a provider 401 quoting a masked
//! key fragment, Pi packet E53), so failure text that leaves the private
//! evidence folder is VIA's own wording plus the error's status, provider
//! `type` and code, each only as a safe token. Raw vendor text is never
//! copied. Pi applies its packet's stricter grammar (§5.4) on its own.

use serde_json::Value;

/// The value that replaces a vendor stop reason that is no token.
pub(crate) const UNKNOWN: &str = "unknown";

/// The longest token VIA copies.
const TOKEN_MAX: usize = 64;

/// The largest error body VIA parses for its `status`, `type` and `code`.
const BODY_MAX: usize = 16 * 1024;

/// What VIA keeps of one vendor error.
#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct ErrorFacts<'a> {
    /// The HTTP-like status.
    pub(crate) status: Option<u16>,
    /// The provider error's `type`, a safe token.
    pub(crate) kind: Option<String>,
    /// The vendor's code, a safe token.
    pub(crate) code: Option<&'a str>,
}

/// `text` when it is a token VIA may copy: `^[A-Za-z0-9_.-]{1,64}$`. A
/// code or type, never prose.
pub(crate) fn token(text: &str) -> Option<&str> {
    ((1..=TOKEN_MAX).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-')))
    .then_some(text)
}

/// VIA's failure text: `lead`, then ` (status N, type T, code C)` naming
/// the facts present.
pub(crate) fn text(lead: &str, facts: &ErrorFacts<'_>) -> String {
    let parts: Vec<String> = [
        facts.status.map(|status| format!("status {status}")),
        facts.kind.as_ref().map(|kind| format!("type {kind}")),
        facts.code.map(|code| format!("code {code}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        lead.to_owned()
    } else {
        format!("{lead} ({})", parts.join(", "))
    }
}

/// The `status` and provider `type` of an error body that is one JSON
/// object of at most 16 KiB (`{"status": N, "error": {"type": T}}` or a
/// top-level `type` other than `error`); anything else gives neither.
pub(crate) fn body_facts(body: &str) -> (Option<u16>, Option<String>) {
    let parsed = (body.len() <= BODY_MAX
        && body.trim_start().starts_with('{')
        && via_routes::json_limits::scan(body.as_bytes()).is_ok())
    .then(|| serde_json::from_str::<Value>(body).ok())
    .flatten();
    let Some(object) = parsed.as_ref().and_then(Value::as_object) else {
        return (None, None);
    };
    let status = object
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok());
    let kind = object
        .get("error")
        .and_then(|error| error.get("type"))
        .or_else(|| object.get("type").filter(|kind| *kind != "error"))
        .and_then(Value::as_str)
        .and_then(token)
        .map(str::to_owned);
    (status, kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_codes_never_prose() {
        assert_eq!(token("invalid_api_key"), Some("invalid_api_key"));
        assert_eq!(token("httpConnectionFailed"), Some("httpConnectionFailed"));
        assert_eq!(token("provider.rate-limit"), Some("provider.rate-limit"));
        assert_eq!(token("-32600"), Some("-32600"));
        assert_eq!(token(""), None);
        assert_eq!(token("Incorrect API key provided: sk-x"), None);
        assert_eq!(token(&"a".repeat(65)), None);
    }

    #[test]
    fn text_names_only_the_present_facts() {
        assert_eq!(text("lead", &ErrorFacts::default()), "lead");
        let facts = ErrorFacts {
            status: Some(401),
            kind: Some("invalid_request_error".to_owned()),
            code: Some("invalid_api_key"),
        };
        assert_eq!(
            text("lead", &facts),
            "lead (status 401, type invalid_request_error, code invalid_api_key)"
        );
    }

    #[test]
    fn body_facts_are_bounded_and_tolerant() {
        let nested = r#"{"type":"error","status":401,"error":{"type":"invalid_request_error","message":"m"}}"#;
        assert_eq!(
            body_facts(nested),
            (Some(401), Some("invalid_request_error".to_owned()))
        );
        assert_eq!(
            body_facts(r#"{"type":"rate_limit_error"}"#),
            (None, Some("rate_limit_error".to_owned()))
        );
        assert_eq!(
            body_facts(r#"{"error":{"type":"bad type!"}}"#),
            (None, None)
        );
        assert_eq!(body_facts("unexpected status 401: text"), (None, None));
        assert_eq!(body_facts("{not json"), (None, None));
        assert_eq!(body_facts("[1]"), (None, None));
        let huge = format!(r#"{{"status":401,"pad":"{}"}}"#, "x".repeat(BODY_MAX));
        assert_eq!(body_facts(&huge), (None, None));
    }
}
