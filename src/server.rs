//! The gateway: one catch-all route in front of the executor.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::error::ApiError;
use crate::executor::{self, Reply, Request};
use crate::registry::Registry;
use crate::store::SqliteStore;

/// Names the caller when `dev_auth` is on. A stand-in until sessions exist; never for a
/// machine anyone else can reach.
pub const DEV_USER_HEADER: &str = "tlb-dev-user";
/// Names the contract that answered.
pub const CONTRACT_HEADER: &str = "tlb-contract";

pub struct App {
    pub registry: Registry,
    pub store: SqliteStore,
    /// Trust the `TLB-Dev-User` header as the caller's identity.
    pub dev_auth: bool,
}

pub fn router(app: Arc<App>) -> Router {
    Router::new().fallback(handle).with_state(app)
}

async fn handle(
    State(app): State<Arc<App>>,
    method: Method,
    uri: Uri,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request = match request(&app, &method, &uri, query.as_deref(), &headers, &body) {
        Ok(request) => request,
        Err(e) => return error(e),
    };
    // SQLite calls block, so they stay off the threads that serve connections.
    let work = tokio::task::spawn_blocking(move || {
        executor::run(&app.registry, &app.store, &request)
    });
    match work.await {
        Ok(Ok(reply)) => answer(reply),
        Ok(Err(e)) => error(e),
        Err(_) => error(ApiError::internal("The endpoint failed.")),
    }
}

fn request(
    app: &App,
    method: &Method,
    uri: &Uri,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Request, ApiError> {
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        Some(
            serde_json::from_slice::<Value>(body)
                .map_err(|e| ApiError::bad_request(format!("The body isn't JSON: {e}")))?,
        )
    };
    let user = match headers.get(DEV_USER_HEADER) {
        Some(value) if app.dev_auth => {
            let text = value
                .to_str()
                .map_err(|_| ApiError::bad_request("The caller's name isn't text."))?
                .trim();
            // Ids are usually numbers, and a number binds as one.
            Some(text.parse::<i64>().map_or(Value::from(text), Value::from))
        }
        _ => None,
    };
    Ok(Request {
        method: method.as_str().to_string(),
        path: uri.path().to_string(),
        query: parse_query(query.unwrap_or_default())?,
        body,
        user,
    })
}

/// `a=1&b=two+words` as pairs.
fn parse_query(query: &str) -> Result<Vec<(String, String)>, ApiError> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            Ok((decode(name)?, decode(value)?))
        })
        .collect()
}

fn decode(text: &str) -> Result<String, ApiError> {
    let bad = || ApiError::bad_request("The query string isn't encoded properly.");
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = text.get(i + 1..i + 3).ok_or_else(bad)?;
                out.push(u8::from_str_radix(hex, 16).map_err(|_| bad())?);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|_| bad())
}

fn answer(reply: Reply) -> Response {
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::OK);
    let mut response = if reply.body.is_null() && status == StatusCode::NO_CONTENT {
        status.into_response()
    } else {
        json(status, &reply.body)
    };
    if let Ok(value) = HeaderValue::from_str(&reply.contract) {
        response.headers_mut().insert(CONTRACT_HEADER, value);
    }
    response
}

fn error(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json(status, &e.body())
}

fn json(status: StatusCode, body: &Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}
