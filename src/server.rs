//! The gateway: one catch-all route in front of the executor.

use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::auth::{Caller, Tokens};
use crate::error::ApiError;
use crate::executor::{self, Drift, Reply, Request};
use crate::explore::{Explore, Hints};
use crate::policy::Policy;
use crate::registry::Registry;
use crate::store::SqliteStore;
use crate::usage::{Call, Usage};

/// Names the caller when `dev_auth` is on. A stand-in until sessions exist; never for a
/// machine anyone else can reach.
pub const DEV_USER_HEADER: &str = "tlb-dev-user";
/// The caller's role when `dev_auth` is on.
pub const DEV_ROLE_HEADER: &str = "tlb-dev-role";
/// Says an unusual name is meant, when it would otherwise be taken for a slip.
pub const CREATE_HEADER: &str = "tlb-create";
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
    /// Who may do what.
    pub policy: Policy,
    /// Checks the signed tokens callers send. None: nobody can sign in that way.
    pub tokens: Option<Tokens>,
    /// Trust the `TLB-Dev-User` header as the caller's identity.
    pub dev_auth: bool,
    /// Where each call is noted. None: nowhere.
    pub usage: Option<Usage>,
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
            policy: Policy::default(),
            tokens: None,
            usage: None,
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
        let started = Instant::now();
        crate::explore::asked();
        let result = self.answer(request, hints);
        let asked = crate::explore::asked();
        if let Some(usage) = &self.usage {
            let took = started.elapsed();
            // Whatever the outcome, the contract is the one that answers this route now.
            let registry = self.registry();
            let contract = registry.find(&request.method, &request.path).map(|(e, _)| &e.contract);
            usage.record(&Call {
                at: crate::auth::now(),
                contract: contract.map(|c| c.id.clone()),
                label: contract.map(|c| c.label()),
                method: request.method.clone(),
                route: contract.map_or(request.path.clone(), |c| c.route.path.clone()),
                status: match &result {
                    Ok((reply, _)) => reply.status,
                    Err(e) => e.status,
                },
                ms: crate::usage::ms(took),
                compiled: asked,
            });
        }
        result
    }

    fn answer(&self, request: &Request, hints: &Hints) -> Result<(Reply, bool), ApiError> {
        // A denied path is denied whether or not something would answer it.
        if self.policy.route_denied(&request.path) {
            return Err(ApiError::forbidden("The policy doesn't allow this."));
        }
        match self.serve_known(request) {
            // The input doesn't fit. While exploring, a field the contract has never heard
            // of is a reason to extend it.
            Some(Err(e)) if e.code == "invalid_input" && self.explore.is_some() => {
                // Unless the path only fits by taking a name for an id: then it is a route
                // nobody has compiled yet.
                let named = self
                    .registry()
                    .find(&request.method, &request.path)
                    .is_some_and(|(endpoint, _)| crate::explore::is_another_route(request, endpoint));
                if !named {
                    return self.drifted(request, hints, e);
                }
            }
            Some(reply) => return reply.map(|r| (r, false)),
            None => {}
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

    /// Decides what a request that doesn't fit its contract is: a bad value, a contradiction
    /// of the contract, or the contract's next field. docs/DESIGN.md, section 5.3.
    fn drifted(
        &self,
        request: &Request,
        hints: &Hints,
        invalid: ApiError,
    ) -> Result<(Reply, bool), ApiError> {
        let Some(explore) = &self.explore else {
            return Err(invalid);
        };
        let (drift, label) = {
            let registry = self.registry();
            let Some((endpoint, _)) = registry.find(&request.method, &request.path) else {
                return Err(invalid);
            };
            (Drift::of(endpoint, request), endpoint.contract.label())
        };
        if let Some((name, takes, sent)) = drift.retyped.first() {
            return Err(ApiError {
                details: invalid.details,
                ..ApiError::new(
                    409,
                    "contract_conflict",
                    format!(
                        "{label} takes {name} as {takes}, and this sends it as {sent}. Callers \
                         rely on that, so it isn't changed for a request. To change it on \
                         purpose, edit the contract and give it a new version."
                    ),
                )
            });
        }
        if drift.unknown.is_empty() {
            return Err(invalid);
        }
        // Only a request that is fine apart from its new fields extends anything: a missing
        // required field or a bad value is still just that.
        if let Some(Err(e)) = self.check_known(&executor::without_unknown(request, &drift)) {
            return Err(if e.code == "invalid_input" { invalid } else { e });
        }
        explore.extend(self, request, hints)?;
        match self.serve_known(request) {
            Some(reply) => reply.map(|r| (r, true)),
            None => Err(ApiError::internal("The extended endpoint doesn't answer its own route.")),
        }
    }

    /// Whether the request's input fits its contract, without running anything.
    fn check_known(&self, request: &Request) -> Option<Result<(), ApiError>> {
        let registry = self.registry();
        let (endpoint, path_values) = registry.find(&request.method, &request.path)?;
        Some(executor::params(endpoint, request, path_values).map(|_| ()))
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
        Some(executor::run(&self.registry(), &self.store, &self.policy, request))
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
    let caller = caller(app, headers)?;
    Ok(Request {
        method: method.as_str().to_string(),
        path: uri.path().to_string(),
        query: parse_query(query.unwrap_or_default())?,
        body,
        user: caller.as_ref().map(|c| c.user.clone()),
        role: caller.and_then(|c| c.role),
    })
}

/// Who is calling: whoever a signed token names, or with `dev_auth` whoever the request says.
/// A token that doesn't check out is an error, not an anonymous call.
fn caller(app: &App, headers: &HeaderMap) -> Result<Option<Caller>, ApiError> {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
    if let Some(tokens) = &app.tokens
        && let Some(token) = text("authorization").and_then(|a| {
            a.strip_prefix("Bearer ").or_else(|| a.strip_prefix("bearer "))
        })
    {
        return tokens.verify(token.trim()).map(Some).map_err(|why| {
            ApiError::new(401, "unauthenticated", format!("The token isn't accepted: {why}."))
        });
    }
    if app.dev_auth
        && let Some(user) = text(DEV_USER_HEADER).filter(|u| !u.is_empty())
    {
        return Ok(Some(Caller {
            user: Caller::id(user),
            role: text(DEV_ROLE_HEADER).filter(|r| !r.is_empty()).map(String::from),
        }));
    }
    Ok(None)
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
        create: text(CREATE_HEADER)?.is_some_and(|v| v.eq_ignore_ascii_case("true")),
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
