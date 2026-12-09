//! What a client is told when a call doesn't work: a status and one JSON envelope.

use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    /// More about the failure, such as each input error.
    pub details: Option<Value>,
    /// The path that was probably meant.
    pub did_you_mean: Option<String>,
}

/// A code a script made up, kept for as long as the process runs. Scripts are written by
/// people, so there are only so many.
pub fn code(text: &str) -> &'static str {
    static CODES: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut codes = CODES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(known) = codes.get(text) {
        return known;
    }
    if codes.len() >= 1024 {
        return "refused";
    }
    let kept: &'static str = Box::leak(text.to_string().into_boxed_str());
    codes.insert(kept);
    kept
}

impl ApiError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> ApiError {
        ApiError {
            status,
            code,
            message: message.into(),
            details: None,
            did_you_mean: None,
        }
    }

    pub fn forbidden(message: impl Into<String>) -> ApiError {
        ApiError::new(403, "forbidden", message)
    }

    pub fn bad_request(message: impl Into<String>) -> ApiError {
        ApiError::new(400, "bad_request", message)
    }

    pub fn unauthenticated() -> ApiError {
        ApiError::new(401, "unauthenticated", "This endpoint needs a signed-in caller.")
    }

    pub fn unknown_route(method: &str, path: &str) -> ApiError {
        ApiError::new(404, "unknown_route", format!("No endpoint {method} {path}."))
    }

    pub fn not_found() -> ApiError {
        ApiError::new(404, "not_found", "Nothing matches.")
    }

    pub fn invalid_input(errors: Vec<Value>) -> ApiError {
        ApiError {
            details: Some(Value::Array(errors)),
            ..ApiError::new(422, "invalid_input", "The input doesn't fit this endpoint.")
        }
    }

    pub fn internal(message: impl Into<String>) -> ApiError {
        ApiError::new(500, "internal", message)
    }

    pub fn body(&self) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(details) = &self.details {
            error["details"] = details.clone();
        }
        if let Some(path) = &self.did_you_mean {
            error["did_you_mean"] = path.as_str().into();
        }
        json!({ "error": error })
    }
}
