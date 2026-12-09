//! What every handler leans on: who is calling, checking the input, running statements in a
//! transaction, and the shape of answers and errors. This file was written out by `tlb eject`
//! and is yours now, like the rest of the project.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use jsonschema::Validator;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::{Map, Value, json};
use sha2::Sha256;

/// The most a request body may hold.
const BODY_LIMIT: usize = 1024 * 1024;

pub struct App {
    write: Mutex<Connection>,
    read: Mutex<Connection>,
    /// The secret callers' tokens are signed with (JWT, HS256).
    secret: Option<Vec<u8>>,
    /// Trust the `X-Dev-User` and `X-Dev-Role` headers. For a developer's machine only.
    dev_auth: bool,
}

impl App {
    /// Opens the database, creating it from `schema` if it has no tables yet.
    pub fn open(path: &Path, schema: &str, secret: Option<String>, dev_auth: bool) -> Result<App, String> {
        let fail = |e: rusqlite::Error| format!("{}: {e}", path.display());
        let write = Connection::open(path).map_err(fail)?;
        write
            .execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
            .map_err(fail)?;
        let tables: i64 = write
            .query_row("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'", [], |r| r.get(0))
            .map_err(fail)?;
        if tables == 0 {
            write.execute_batch(schema).map_err(fail)?;
        }
        let read = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(fail)?;
        read.execute_batch("PRAGMA busy_timeout = 5000;").map_err(fail)?;
        if secret.as_ref().is_some_and(|s| s.len() < 32) {
            return Err("the token secret must be at least 32 characters".into());
        }
        Ok(App {
            write: Mutex::new(write),
            read: Mutex::new(read),
            secret: secret.map(String::into_bytes),
            dev_auth,
        })
    }

    /// Runs `work` in a transaction that may write. It is kept if `work` succeeds.
    pub fn write<T>(&self, work: impl FnOnce(&Tx<'_>) -> Result<T, Failure>) -> Result<T, Failure> {
        transaction(&self.write, "BEGIN IMMEDIATE", work)
    }

    /// Runs `work` in a transaction on a connection that can only read.
    pub fn read<T>(&self, work: impl FnOnce(&Tx<'_>) -> Result<T, Failure>) -> Result<T, Failure> {
        transaction(&self.read, "BEGIN", work)
    }
}

fn transaction<T>(
    conn: &Mutex<Connection>,
    begin: &str,
    work: impl FnOnce(&Tx<'_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let conn = conn.lock().unwrap_or_else(|e| e.into_inner());
    conn.execute_batch(begin).map_err(Failure::from)?;
    let result = work(&Tx { conn: &conn }).and_then(|value| {
        conn.execute_batch("COMMIT").map_err(Failure::from)?;
        Ok(value)
    });
    if result.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    result
}

/// How to present a column SQLite has no type for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// 0 and 1 as false and true.
    Boolean,
    /// Text that holds JSON, as the JSON.
    Json,
}

pub struct Tx<'a> {
    conn: &'a Connection,
}

impl Tx<'_> {
    /// Exactly one row, as an object. None is a 404. Its values can be bound by later
    /// statements as `:{name}_{column}`.
    pub fn one(&self, name: &str, sql: &str, p: &mut Params, kinds: &[(&str, Kind)]) -> Result<Value, Failure> {
        match self.optional(name, sql, p, kinds)? {
            Value::Null => Err(Failure::not_found()),
            row => Ok(row),
        }
    }

    /// One row as an object, or null.
    pub fn optional(&self, name: &str, sql: &str, p: &mut Params, kinds: &[(&str, Kind)]) -> Result<Value, Failure> {
        let (columns, mut rows) = self.rows(sql, p, kinds)?;
        if rows.len() > 1 {
            eprintln!("{name} expects one row and got {}", rows.len());
            return Err(Failure::internal());
        }
        let row = rows.pop();
        for column in &columns {
            let value = row.as_ref().map_or(Value::Null, |r| r[column].clone());
            p.0.insert(format!("{name}_{column}"), value);
        }
        Ok(row.unwrap_or(Value::Null))
    }

    /// Any number of rows, as an array.
    pub fn many(&self, sql: &str, p: &Params, kinds: &[(&str, Kind)]) -> Result<Value, Failure> {
        Ok(Value::Array(self.rows(sql, p, kinds)?.1))
    }

    /// Runs a statement whose rows don't matter.
    pub fn none(&self, sql: &str, p: &Params) -> Result<Value, Failure> {
        self.rows(sql, p, &[])?;
        Ok(Value::Null)
    }

    fn rows(&self, sql: &str, p: &Params, kinds: &[(&str, Kind)]) -> Result<(Vec<String>, Vec<Value>), Failure> {
        let mut stmt = self.conn.prepare_cached(sql)?;
        for i in 1..=stmt.parameter_count() {
            let name = stmt.parameter_name(i).map(|n| n[1..].to_string()).unwrap_or_default();
            let Some(value) = p.0.get(&name) else {
                eprintln!("a statement binds :{name}, which has no value");
                return Err(Failure::internal());
            };
            stmt.raw_bind_parameter(i, to_sql(value))?;
        }
        let columns: Vec<String> = stmt.column_names().map(|c| c.to_string()).collect();
        let mut out = Vec::new();
        let mut rows = stmt.raw_query();
        while let Some(row) = rows.next()? {
            let mut object = Map::new();
            for (i, column) in columns.iter().enumerate() {
                let kind = kinds.iter().find(|(name, _)| name == column).map(|(_, kind)| *kind);
                object.insert(column.clone(), from_sql(row.get_ref(i)?, kind));
            }
            out.push(Value::Object(object));
        }
        Ok((columns, out))
    }
}

fn to_sql(value: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as Sql;
    match value {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(*b as i64),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Sql::Integer(i),
            None => Sql::Real(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => Sql::Text(s.clone()),
        other => Sql::Text(other.to_string()),
    }
}

fn from_sql(value: ValueRef<'_>, kind: Option<Kind>) -> Value {
    let plain = match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(b.iter().map(|x| format!("{x:02x}")).collect()),
    };
    match (kind, &plain) {
        (Some(Kind::Boolean), Value::Number(n)) => Value::Bool(n.as_f64() != Some(0.0)),
        (Some(Kind::Json), Value::String(s)) => serde_json::from_str(s).unwrap_or(plain),
        _ => plain,
    }
}

/// The values statements bind by name.
#[derive(Debug, Default)]
pub struct Params(BTreeMap<String, Value>);

impl Params {
    /// Binds the caller as `:auth_user` and `:auth_role`.
    pub fn caller(&mut self, caller: &Caller) {
        self.0.insert("auth_user".into(), caller.user.clone());
        self.0.insert("auth_role".into(), caller.role.clone().map_or(Value::Null, Value::from));
    }

    pub fn set(&mut self, name: &str, value: Value) {
        self.0.insert(name.into(), value);
    }

    pub fn get(&self, name: &str) -> &Value {
        self.0.get(name).unwrap_or(&Value::Null)
    }
}

/// Who is calling.
#[derive(Debug, Clone)]
pub struct Caller {
    pub user: Value,
    pub role: Option<String>,
}

/// One request, as a handler sees it.
pub struct Call {
    path: BTreeMap<String, String>,
    query: Vec<(String, String)>,
    body: Option<Value>,
    caller: Option<Caller>,
}

impl Call {
    /// The signed-in caller. None is a 401.
    pub fn caller(&self) -> Result<&Caller, Failure> {
        self.caller.as_ref().ok_or_else(|| {
            Failure::new(401, "unauthenticated", "This endpoint needs a signed-in caller.")
        })
    }

    /// The signed-in caller, who must have this role.
    pub fn role(&self, role: &str) -> Result<&Caller, Failure> {
        let caller = self.caller()?;
        if caller.role.as_deref() != Some(role) {
            return Err(Failure::new(403, "forbidden", format!("This endpoint is for callers with the role {role}.")));
        }
        Ok(caller)
    }
}

/// The JSON Schemas of what a handler takes from the path, the query and the body. A part
/// with no schema takes nothing.
pub struct Input {
    path: Option<&'static str>,
    query: Option<&'static str>,
    body: Option<&'static str>,
    ready: OnceLock<[Option<Part>; 3]>,
}

struct Part {
    validator: Validator,
    properties: Map<String, Value>,
}

impl Input {
    pub const fn new(path: Option<&'static str>, query: Option<&'static str>, body: Option<&'static str>) -> Input {
        Input { path, query, body, ready: OnceLock::new() }
    }

    /// Checks the request against the schemas and gives every declared field a value: what
    /// was sent, else the schema's default, else null.
    pub fn check(&self, call: &Call) -> Result<Params, Failure> {
        let [path, query, body] = self.ready.get_or_init(|| {
            [self.path, self.query, self.body].map(|schema| {
                let schema: Value = serde_json::from_str(schema?).expect("a schema is JSON");
                Some(Part {
                    validator: jsonschema::validator_for(&schema).expect("a schema is valid"),
                    properties: schema["properties"].as_object().cloned().unwrap_or_default(),
                })
            })
        });
        let mut errors = Vec::new();
        let mut params = Params::default();

        let sent_path = coerce(call.path.clone(), path);
        let sent_query = coerce(call.query.iter().cloned().collect(), query);
        let sent_body = match &call.body {
            None | Some(Value::Null) => json!({}),
            Some(body) => body.clone(),
        };
        for (what, part, sent) in [("path", path, &sent_path), ("query", query, &sent_query), ("body", body, &sent_body)] {
            match part {
                Some(part) => {
                    for e in part.validator.iter_errors(sent) {
                        errors.push(json!({ "in": what, "at": e.instance_path().to_string(), "message": e.to_string() }));
                    }
                }
                // Path values are part of the route that matched; without a schema they are text.
                None if what == "path" => {
                    params.0.extend(sent.as_object().cloned().unwrap_or_default());
                }
                None => {
                    if sent.as_object().is_none_or(|o| !o.is_empty()) {
                        errors.push(json!({ "in": what, "at": "", "message": format!("This endpoint takes no {what}.") }));
                    }
                }
            }
        }
        if !errors.is_empty() {
            return Err(Failure {
                details: Some(Value::Array(errors)),
                ..Failure::new(422, "invalid_input", "The input doesn't fit this endpoint.")
            });
        }
        for (part, sent) in [(path, &sent_path), (query, &sent_query), (body, &sent_body)] {
            for (name, schema) in part.iter().flat_map(|p| &p.properties) {
                let value = sent.get(name).or_else(|| schema.get("default")).cloned().unwrap_or(Value::Null);
                params.0.insert(name.clone(), value);
            }
        }
        Ok(params)
    }
}

/// Text from the path or the query, read as the type its schema asks for. Text that doesn't
/// read as that type is left alone, for the schema to refuse.
fn coerce(values: BTreeMap<String, String>, part: &Option<Part>) -> Value {
    let map: Map<String, Value> = values
        .into_iter()
        .map(|(name, text)| {
            let schema = part.as_ref().and_then(|p| p.properties.get(&name));
            let types: Vec<&str> = match schema.map(|s| &s["type"]) {
                Some(Value::String(t)) => vec![t.as_str()],
                Some(Value::Array(ts)) => ts.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            let value = types
                .iter()
                .find_map(|t| match *t {
                    "integer" => text.parse::<i64>().ok().map(Value::from),
                    "number" => text.parse::<f64>().ok().and_then(|f| serde_json::Number::from_f64(f).map(Value::Number)),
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

/// An answer: a status and a JSON body.
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

impl Reply {
    pub fn new(status: u16, body: Value) -> Reply {
        Reply { status, body }
    }
}

/// An error answer: `{"error": {"code", "message", "details"?}}`.
#[derive(Debug)]
pub struct Failure {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub details: Option<Value>,
}

impl Failure {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Failure {
        Failure { status, code, message: message.into(), details: None }
    }

    pub fn not_found() -> Failure {
        Failure::new(404, "not_found", "Nothing matches.")
    }

    pub fn internal() -> Failure {
        Failure::new(500, "internal", "The endpoint failed.")
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(e: rusqlite::Error) -> Failure {
        match e.sqlite_error_code() {
            Some(ErrorCode::ConstraintViolation) => Failure::new(409, "conflict", e.to_string()),
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
                Failure::new(503, "busy", "The database is busy. Try again.")
            }
            _ => {
                eprintln!("a statement failed: {e}");
                Failure::internal()
            }
        }
    }
}

fn respond(status: u16, body: &Value) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if status == StatusCode::NO_CONTENT || body.is_null() && status.is_success() {
        return status.into_response();
    }
    let mut response = (status, body.to_string()).into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn failure(f: Failure) -> Response {
    let mut error = json!({ "code": f.code, "message": f.message });
    if let Some(details) = f.details {
        error["details"] = details;
    }
    respond(f.status, &json!({ "error": error }))
}

/// Answers a request with a handler. `template` is the handler's path, such as `/todos/{id}`.
pub async fn serve(
    app: Arc<App>,
    request: Request,
    template: &'static str,
    handle: fn(&App, &Call) -> Result<Reply, Failure>,
) -> Response {
    let (parts, body) = request.into_parts();
    let Ok(body) = axum::body::to_bytes(body, BODY_LIMIT).await else {
        return failure(Failure::new(400, "bad_request", "The body is too large."));
    };
    let call = match call(&app, template, parts.uri.path(), parts.uri.query(), &parts.headers, &body) {
        Ok(call) => call,
        Err(f) => return failure(f),
    };
    // SQLite calls block, so they stay off the threads that serve connections.
    match tokio::task::spawn_blocking(move || handle(&app, &call)).await {
        Ok(Ok(reply)) => respond(reply.status, &reply.body),
        Ok(Err(f)) => failure(f),
        Err(_) => failure(Failure::internal()),
    }
}

/// Anything no handler answers.
pub async fn unknown(request: Request) -> Response {
    failure(Failure::new(404, "unknown_route", format!("No endpoint {} {}.", request.method(), request.uri().path())))
}

fn call(app: &App, template: &str, path: &str, query: Option<&str>, headers: &HeaderMap, body: &Bytes) -> Result<Call, Failure> {
    let bad = |message: &str| Failure::new(400, "bad_request", message);
    let segments = |s: &str| s.split('/').filter(|p| !p.is_empty()).map(String::from).collect::<Vec<_>>();
    let mut values = BTreeMap::new();
    for (pattern, part) in segments(template).iter().zip(segments(path)) {
        if let Some(name) = pattern.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
            values.insert(name.to_string(), decode(&part, false).ok_or_else(|| bad("The path isn't readable."))?);
        }
    }
    let mut pairs = Vec::new();
    for pair in query.unwrap_or_default().split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let read = |s: &str| decode(s, true).ok_or_else(|| bad("The query string isn't readable."));
        pairs.push((read(name)?, read(value)?));
    }
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        Some(serde_json::from_slice::<Value>(body).map_err(|e| bad(&format!("The body isn't JSON: {e}")))?)
    };
    Ok(Call { path: values, query: pairs, body, caller: caller(app, headers)? })
}

/// `%41` becomes `A`, and in a query `+` a space. None if the result isn't text.
fn decode(s: &str, plus: bool) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                out.push(u8::from_str_radix(s.get(i + 1..i + 3)?, 16).ok()?);
                i += 3;
            }
            b'+' if plus => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Who is calling: whoever a signed token names, or with `dev_auth` whoever the request says.
/// A token that doesn't check out is an error, not an anonymous call.
fn caller(app: &App, headers: &HeaderMap) -> Result<Option<Caller>, Failure> {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
    let id = |text: &str| text.parse::<i64>().map_or(Value::from(text), Value::from);
    if let Some(secret) = &app.secret
        && let Some(token) = text("authorization").and_then(|a| a.strip_prefix("Bearer ").or_else(|| a.strip_prefix("bearer ")))
    {
        return verify(secret, token.trim(), &id).map(Some).map_err(|why| {
            Failure::new(401, "unauthenticated", format!("The token isn't accepted: {why}."))
        });
    }
    if app.dev_auth
        && let Some(user) = text("x-dev-user").filter(|u| !u.is_empty())
    {
        return Ok(Some(Caller { user: id(user), role: text("x-dev-role").filter(|r| !r.is_empty()).map(String::from) }));
    }
    Ok(None)
}

/// Checks a JWT signed with HMAC-SHA256: `sub` is the caller, `role` their role, and `exp`
/// must be there and ahead.
fn verify(secret: &[u8], token: &str, id: &dyn Fn(&str) -> Value) -> Result<Caller, &'static str> {
    let mut parts = token.split('.');
    let (Some(header), Some(claims), Some(signature), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("it isn't a token");
    };
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|_| "it isn't a token");
    let head: Value = serde_json::from_slice(&decode(header)?).map_err(|_| "it isn't a token")?;
    // Only the one algorithm: a token that picks its own picks its own check.
    if head["alg"] != "HS256" {
        return Err("it isn't signed with HS256");
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|_| "the secret is unusable")?;
    mac.update(header.as_bytes());
    mac.update(b".");
    mac.update(claims.as_bytes());
    mac.verify_slice(&decode(signature)?).map_err(|_| "its signature is wrong")?;

    let claims: Value = serde_json::from_slice(&decode(claims)?).map_err(|_| "it isn't a token")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    match claims["exp"].as_i64() {
        Some(exp) if exp > now => {}
        Some(_) => return Err("it has expired"),
        None => return Err("it has no expiry"),
    }
    if claims["nbf"].as_i64().is_some_and(|nbf| nbf > now) {
        return Err("it isn't valid yet");
    }
    let user = match &claims["sub"] {
        Value::String(s) if !s.is_empty() => id(s),
        Value::Number(n) => Value::Number(n.clone()),
        _ => return Err("it has no subject"),
    };
    Ok(Caller { user, role: claims["role"].as_str().filter(|r| !r.is_empty()).map(String::from) })
}
