//! Answering one request from a contract: check the input, bind it, run the steps, shape the
//! answer. No model is involved. docs/DESIGN.md, section 6.1.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::contract::{AUTH_ROLE, AUTH_USER, Auth};
use crate::error::ApiError;
use crate::policy::{Kind, Policy};
use crate::registry::{Endpoint, Part, Registry, reference};
use crate::store::{SqliteStore, StoreError};

/// A request as the gateway hands it over.
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Option<Value>,
    /// Who is calling, if the gateway knows.
    pub user: Option<Value>,
    /// Their role, if they have one.
    pub role: Option<String>,
}

impl Request {
    /// Checks that the caller is someone `auth` lets in.
    pub fn allowed_by(&self, auth: &Auth) -> Result<(), ApiError> {
        match auth {
            Auth::Public => Ok(()),
            _ if self.user.is_none() => Err(ApiError::unauthenticated()),
            Auth::User => Ok(()),
            Auth::Role(role) if self.role.as_ref() == Some(role) => Ok(()),
            Auth::Role(role) => Err(ApiError::forbidden(format!(
                "This endpoint is for callers with the role {role}."
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
    /// The contract that answered, as `id@version`.
    pub contract: String,
}

pub fn run(
    registry: &Registry,
    store: &SqliteStore,
    policy: &Policy,
    request: &Request,
) -> Result<Reply, ApiError> {
    let (endpoint, path_values) = registry
        .find(&request.method, &request.path)
        .ok_or_else(|| ApiError::unknown_route(&request.method, &request.path))?;
    let contract = &endpoint.contract;

    // The contract says who it was written for; the policy says who may call today. Both hold.
    request.allowed_by(&contract.auth)?;
    if let Some(entity) = endpoint.template.entity() {
        let kind = Kind::of(&request.method, endpoint.template.params().next().is_some());
        match policy.rule(&entity, kind) {
            Some(rule) => request.allowed_by(&rule.auth)?,
            None => return Err(ApiError::forbidden("The policy doesn't allow this.")),
        }
    }
    let params = params(endpoint, request, path_values)?;

    let results = store
        .execute(&contract.steps, &params, endpoint.read_only)
        .map_err(|e| match e {
            StoreError::NotFound { .. } => ApiError::not_found(),
            StoreError::Refused { status, code, message } => {
                ApiError::new(status, crate::error::code(&code), message)
            }
            StoreError::Constraint(m) => ApiError::new(409, "conflict", m),
            StoreError::Busy => ApiError::new(503, "busy", "The database is busy. Try again."),
            other => {
                eprintln!("tlb: {} failed: {other}", contract.label());
                ApiError::internal("The endpoint failed.")
            }
        })?;
    Ok(Reply {
        status: contract.output.status,
        body: shape(&contract.output.body, &results),
        contract: contract.label(),
    })
}

/// How a request differs from what its contract takes, beyond a bad value.
#[derive(Debug, Default, PartialEq)]
pub struct Drift {
    /// Fields the contract has never heard of: `(part, name)`.
    pub unknown: Vec<(&'static str, String)>,
    /// Body fields sent as another type than the contract takes: `(name, takes, sent)`.
    pub retyped: Vec<(String, String, &'static str)>,
}

impl Drift {
    pub fn of(endpoint: &Endpoint, request: &Request) -> Drift {
        let mut drift = Drift::default();
        for (name, _) in &request.query {
            if !endpoint.query.properties.contains_key(name) {
                drift.unknown.push(("query", name.clone()));
            }
        }
        if let Some(Value::Object(body)) = &request.body {
            for (name, value) in body {
                match endpoint.body.properties.get(name) {
                    None => drift.unknown.push(("body", name.clone())),
                    Some(schema) => {
                        let takes = types_of(schema);
                        let sent = type_of(value);
                        let fits = takes.is_empty()
                            || takes.contains(&sent)
                            || (sent == "integer" && takes.contains(&"number"));
                        // A null where none is taken is a bad value, not another type.
                        if !fits && sent != "null" {
                            drift.retyped.push((name.clone(), takes.join(" or "), sent));
                        }
                    }
                }
            }
        }
        drift.unknown.dedup();
        drift
    }
}

/// The request without the fields its contract doesn't know.
pub fn without_unknown(request: &Request, drift: &Drift) -> Request {
    let unknown = |part: &str, name: &str| drift.unknown.iter().any(|(p, n)| *p == part && n == name);
    let mut known = request.clone();
    known.query.retain(|(name, _)| !unknown("query", name));
    if let Some(Value::Object(body)) = &mut known.body {
        body.retain(|name, _| !unknown("body", name));
    }
    known
}

fn type_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Everything the steps may bind: the caller, and the checked input.
pub fn params(
    endpoint: &Endpoint,
    request: &Request,
    path_values: BTreeMap<String, String>,
) -> Result<BTreeMap<String, Value>, ApiError> {
    let mut params = BTreeMap::new();
    if endpoint.contract.auth != Auth::Public {
        let user = request.user.clone().ok_or_else(ApiError::unauthenticated)?;
        params.insert(AUTH_USER.to_string(), user);
        let role = request.role.clone().map_or(Value::Null, Value::from);
        params.insert(AUTH_ROLE.to_string(), role);
    }
    params.extend(inputs(endpoint, request, path_values)?);
    Ok(params)
}

/// Checks the three parts of the input against their schemas and gives every declared
/// parameter a value: what was sent, else the schema's default, else null.
fn inputs(
    endpoint: &Endpoint,
    request: &Request,
    path_values: BTreeMap<String, String>,
) -> Result<BTreeMap<String, Value>, ApiError> {
    let mut errors = Vec::new();
    let mut params = BTreeMap::new();

    // Path values always exist; without a schema they are bound as text.
    let path = coerce(path_values, &endpoint.path);
    validate(&endpoint.path, "path", &path, &mut errors);
    if endpoint.path.validator.is_none() {
        params.extend(path.as_object().cloned().unwrap_or_default());
    }

    let query: BTreeMap<String, String> = request.query.iter().cloned().collect();
    let query = coerce(query, &endpoint.query);
    validate(&endpoint.query, "query", &query, &mut errors);

    let body = match &request.body {
        None | Some(Value::Null) => json!({}),
        Some(body) => body.clone(),
    };
    validate(&endpoint.body, "body", &body, &mut errors);

    if !errors.is_empty() {
        return Err(ApiError::invalid_input(errors));
    }
    for (part, sent) in [
        (&endpoint.path, &path),
        (&endpoint.query, &query),
        (&endpoint.body, &body),
    ] {
        for (name, schema) in &part.properties {
            let value = sent
                .get(name)
                .or_else(|| schema.get("default"))
                .cloned()
                .unwrap_or(Value::Null);
            params.insert(name.clone(), value);
        }
    }
    Ok(params)
}

/// A part with no schema accepts nothing; one with a schema accepts what the schema does.
fn validate(part: &Part, what: &str, sent: &Value, errors: &mut Vec<Value>) {
    match &part.validator {
        Some(validator) => {
            for e in validator.iter_errors(sent) {
                errors.push(json!({
                    "in": what,
                    "at": e.instance_path().to_string(),
                    "message": e.to_string(),
                }));
            }
        }
        // The path is the exception: its values are part of the route that matched.
        None if what == "path" => {}
        None => {
            if sent.as_object().is_none_or(|o| !o.is_empty()) {
                errors.push(json!({
                    "in": what,
                    "at": "",
                    "message": format!("This endpoint takes no {what}."),
                }));
            }
        }
    }
}

/// Text from the path or the query, read as the type its schema asks for. Text that doesn't
/// read as that type is left alone, for the schema to refuse.
fn coerce(values: BTreeMap<String, String>, part: &Part) -> Value {
    let map: Map<String, Value> = values
        .into_iter()
        .map(|(name, text)| {
            let types = part.properties.get(&name).map(types_of).unwrap_or_default();
            let value = types
                .iter()
                .find_map(|t| match *t {
                    "integer" => text.parse::<i64>().ok().map(Value::from),
                    "number" => text.parse::<f64>().ok().and_then(|f| {
                        serde_json::Number::from_f64(f).map(Value::Number)
                    }),
                    "boolean" => match text.as_str() {
                        "true" | "1" => Some(Value::Bool(true)),
                        "false" | "0" => Some(Value::Bool(false)),
                        _ => None,
                    },
                    "null" if text.is_empty() => Some(Value::Null),
                    _ => None,
                })
                .unwrap_or(Value::String(text));
            (name, value)
        })
        .collect();
    Value::Object(map)
}

/// The `type` of a property's schema: one name or a list of them.
fn types_of(schema: &Value) -> Vec<&str> {
    match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// The output mapping with each `$step` and `$step.column` replaced by what the steps gave.
fn shape(body: &Value, results: &BTreeMap<String, Value>) -> Value {
    match body {
        Value::String(s) => match reference(s) {
            Some((step, None)) => results.get(step).cloned().unwrap_or(Value::Null),
            Some((step, Some(column))) => results
                .get(step)
                .and_then(|row| row.get(column))
                .cloned()
                .unwrap_or(Value::Null),
            None => Value::String(s.strip_prefix('$').unwrap_or(s).to_string()),
        },
        Value::Array(items) => Value::Array(items.iter().map(|v| shape(v, results)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), shape(v, results)))
                .collect(),
        ),
        other => other.clone(),
    }
}
