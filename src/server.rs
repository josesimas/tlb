//! The gateway: one catch-all route in front of the executor.

use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::error::ApiError;
use crate::executor::{self, Reply, Request};
use crate::explore::{Explore, Hints};
use crate::registry::Registry;
use crate::store::SqliteStore;

/// Names the caller when `dev_auth` is on. A stand-in until sessions exist; never for a
/// machine anyone else can reach.
pub const DEV_USER_HEADER: &str = "tlb-dev-user";
/// Names the contract that answered.
pub const CONTRACT_HEADER: &str = "tlb-contract";
/// Set on the answer to the call that made its contract.
pub const COMPILED_HEADER: &str = "tlb-compiled";
/// One sentence on what a call should do. Only read when the call has no contract yet.
pub const INTENT_HEADER: &str = "tlb-intent";
/// The JSON Schema of the response a call expects. Only read when it has no contract yet.
pub const RETURNS_HEADER: &str = "tlb-returns";

/// How long a served write waits for a compilation to end before it is told to come back.
const GATE_WAIT: Duration = Duration::from_secs(30);

pub struct App {
    pub registry: RwLock<Registry>,
    pub store: SqliteStore,
    /// Trust the `TLB-Dev-User` header as the caller's identity.
    pub dev_auth: bool,
    /// Compiles a contract on a miss. None: frozen, and a miss is a 404.
    pub explore: Option<Explore>,
    /// Served writes hold this shared; a compilation holds it alone.
    pub gate: RwLock<()>,
}

impl App {
    pub fn new(registry: Registry, store: SqliteStore, dev_auth: bool, explore: Option<Explore>) -> App {
        App {
            registry: RwLock::new(registry),
            store,
            dev_auth,
            explore,
            gate: RwLock::new(()),
        }
    }

    fn registry(&self) -> RwLockReadGuard<'_, Registry> {
        self.registry.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Answers a request from its contract, compiling one first if there is none and this is
    /// explore mode. The flag says whether this call made the contract.
    pub fn serve(&self, request: &Request, hints: &Hints) -> Result<(Reply, bool), ApiError> {
        if let Some(reply) = self.serve_known(request) {
            return reply.map(|r| (r, false));
        }
        let Some(explore) = &self.explore else {
            return Err(ApiError::unknown_route(&request.method, &request.path));
        };
        explore.compile(self, request, hints)?;
        // The same path every later call takes, so the first answer and the hundredth come
        // from the same code.
        match self.serve_known(request) {
            Some(reply) => reply.map(|r| (r, true)),
            None => Err(ApiError::internal("The new endpoint doesn't answer its own route.")),
        }
    }

    /// None if no contract answers the request.
    fn serve_known(&self, request: &Request) -> Option<Result<Reply, ApiError>> {
        // Whether it writes is looked up first and the registry let go, so that nothing waits
        // at the gate while holding the registry a compilation needs.
        let writes = {
            let registry = self.registry();
            let (endpoint, _) = registry.find(&request.method, &request.path)?;
            !endpoint.read_only
        };
        let _gate = if writes {
            match self.wait_at_gate() {
                Ok(gate) => Some(gate),
                Err(e) => return Some(Err(e)),
            }
        } else {
            None
        };
        Some(executor::run(&self.registry(), &self.store, request))
    }

    fn wait_at_gate(&self) -> Result<RwLockReadGuard<'_, ()>, ApiError> {
        let started = Instant::now();
        loop {
            match self.gate.try_read() {
                Ok(gate) => return Ok(gate),
                Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) if started.elapsed() < GATE_WAIT => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => {
                    return Err(ApiError::new(
                        503,
                        "compiling",
                        "An endpoint is being compiled. Try again shortly.",
                    ));
                }
            }
        }
    }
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
    let hints = match hints(&headers) {
        Ok(hints) => hints,
        Err(e) => return error(e),
    };
    // SQLite calls block, and a compilation waits on a model, so both stay off the threads
    // that serve connections.
    let work = tokio::task::spawn_blocking(move || app.serve(&request, &hints));
    match work.await {
        Ok(Ok((reply, compiled))) => {
            let mut response = answer(reply);
            if compiled {
                response
                    .headers_mut()
                    .insert(COMPILED_HEADER, HeaderValue::from_static("true"));
            }
            response
        }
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

fn hints(headers: &HeaderMap) -> Result<Hints, ApiError> {
    let text = |name: &str| -> Result<Option<&str>, ApiError> {
        headers
            .get(name)
            .map(|v| v.to_str().map(str::trim))
            .transpose()
            .map_err(|_| ApiError::bad_request(format!("The {name} header isn't text.")))
    };
    let returns = match text(RETURNS_HEADER)? {
        Some(schema) => Some(serde_json::from_str::<Value>(schema).map_err(|e| {
            ApiError::bad_request(format!("The {RETURNS_HEADER} header isn't JSON: {e}"))
        })?),
        None => None,
    };
    Ok(Hints {
        intent: text(INTENT_HEADER)?.filter(|s| !s.is_empty()).map(String::from),
        returns,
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
