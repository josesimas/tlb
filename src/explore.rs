//! Explore mode: a request no contract answers is compiled into one. The compiler designs the
//! tables and writes the SQL; this side builds the brief, checks what comes back, registers
//! the contract and writes it to a file. docs/DESIGN.md, sections 6.2 and 8.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::compiler::{CompileError, Compiler, Plan, Prepared};
use crate::contract::{AUTH_PREFIX, AUTH_USER, Auth, ColumnType, Contract, Route, State};
use crate::error::ApiError;
use crate::executor::Request;
use crate::registry::{Endpoint, is_name};
use crate::server::App;

/// Until there is a policy file, every new table is private to the caller who writes to it,
/// and this column says whose a row is.
const OWNER_COLUMN: &str = "owner_id";

/// What TLB asks of every plan, sent ahead of the application's own rules.
const STANDING_RULES: &str = "Declare a column that holds true or false as BOOLEAN, not INTEGER (SQLite stores 1 and 0 either way). The backend answers a BOOLEAN column as true or false.";

/// What a client may say about a call beyond the call itself.
#[derive(Debug, Clone, Default)]
pub struct Hints {
    /// One sentence on what the call should do.
    pub intent: Option<String>,
    /// The JSON Schema of the response it expects.
    pub returns: Option<Value>,
}

pub struct Explore {
    pub compiler: Box<dyn Compiler>,
    /// Where contracts are written.
    pub contracts: PathBuf,
    /// Server-side rules in plain language, read fresh for each compilation.
    pub rules: PathBuf,
    /// One compilation at a time.
    lock: Mutex<()>,
}

impl Explore {
    pub fn new(compiler: Box<dyn Compiler>, contracts: PathBuf, rules: PathBuf) -> Explore {
        Explore {
            compiler,
            contracts,
            rules,
            lock: Mutex::new(()),
        }
    }

    /// Compiles a contract for `request`, which no contract answers, and registers it. The
    /// request itself is then served like any other.
    pub fn compile(&self, app: &App, request: &Request, hints: &Hints) -> Result<(), ApiError> {
        // New tables are owned by their caller, so there has to be one.
        if request.user.is_none() {
            return Err(ApiError::unauthenticated());
        }
        let shape = Shape::of(request)?;

        let _one_at_a_time = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        // Someone else may have compiled this route while we waited.
        if read(&app.registry).find(&request.method, &request.path).is_some() {
            return Ok(());
        }
        // Served writes wait: the compiler holds the database's write lock while it works, and
        // undoing a failed compilation must not discard a row written meanwhile.
        let _no_writes = app.gate.write().unwrap_or_else(|e| e.into_inner());

        let brief = self.brief(app, request, hints, &shape);
        let plan = match self.compiler.prepare(&brief).map_err(unavailable)? {
            Prepared::Plan(plan) => plan,
            Prepared::Refuse(r) => {
                return Err(match r.reason.as_str() {
                    "duplicate" => {
                        let mut e = ApiError::unknown_route(&request.method, &request.path);
                        if let Some(table) = &r.same_as {
                            e.message = format!("{} {}", e.message, r.message);
                            e.details = Some(json!({ "did_you_mean": format!("/{table}") }));
                        }
                        e
                    }
                    "ambiguous" => ApiError::new(422, "needs_rule", r.message),
                    _ => ApiError::new(422, "unsupported", r.message),
                });
            }
        };
        let op_id = plan.op_id;
        let changed_schema = !plan.ddl.is_empty();
        let registered = self.register(app, request, hints, &shape, plan);
        if let Err(reason) = &registered {
            eprintln!(
                "tlb: the plan for {} {} didn't hold up: {reason}",
                request.method, shape.template
            );
            if changed_schema
                && let Err(e) = self.compiler.undo(op_id)
            {
                eprintln!("tlb: and its schema change (operation {op_id}) couldn't be undone: {e}");
            }
        }
        registered.map_err(|reason| ApiError::new(422, "compile_failed", reason))
    }

    fn brief(&self, app: &App, request: &Request, hints: &Hints, shape: &Shape) -> Value {
        let related: Vec<Value> = read(&app.registry)
            .endpoints()
            .iter()
            .filter(|e| e.template.first_literal() == Some(shape.entity.as_str()))
            .map(|e| {
                let c = &e.contract;
                json!({ "route": c.route, "steps": c.steps, "input": c.input, "output": c.output })
            })
            .collect();
        let mut params = shape.params.clone();
        params.push(AUTH_USER.to_string());
        let mut brief = json!({
            "route": { "method": request.method, "path": shape.template },
            "sample": {
                "path": shape.path,
                "query": shape.query,
                "body": request.body,
            },
            "params": params,
            "hints": { "intent": hints.intent, "returns": hints.returns },
            "policy": { "entity": shape.entity, "owner_column": OWNER_COLUMN },
            "related": related,
        });
        let own = std::fs::read_to_string(&self.rules).unwrap_or_default();
        brief["rules"] = format!("{STANDING_RULES}

{}", own.trim()).trim().into();
        brief
    }

    /// Makes a contract of the plan, checks it against the database and adds it.
    fn register(
        &self,
        app: &App,
        request: &Request,
        hints: &Hints,
        shape: &Shape,
        plan: Plan,
    ) -> Result<(), String> {
        let mut steps = plan.steps;
        // SQLite has no booleans. A column named like a boolean of the input or of the expected
        // response is answered as one.
        let booleans = boolean_names(&[
            plan.input.path.as_ref(),
            plan.input.query.as_ref(),
            plan.input.body.as_ref(),
            hints.returns.as_ref(),
        ]);
        let mut tables = plan.tables;
        // And a column that another contract on the same tables already answers in some way is
        // answered that way here, so a list and a single row agree.
        let mut known: BTreeMap<String, ColumnType> = booleans
            .into_iter()
            .map(|name| (name, ColumnType::Boolean))
            .collect();
        let mine = tables.all();
        for endpoint in read(&app.registry).endpoints() {
            let c = &endpoint.contract;
            if c.tables.all().iter().any(|t| mine.contains(t)) {
                for step in &c.steps {
                    for (column, as_type) in &step.columns {
                        known.entry(column.clone()).or_insert(*as_type);
                    }
                }
            }
        }
        let infos = app.store.check(&steps).map_err(|e| e.to_string())?;
        for (step, info) in steps.iter_mut().zip(&infos) {
            // What the schema says comes first.
            for column in &info.booleans {
                step.columns.entry(column.clone()).or_insert(ColumnType::Boolean);
            }
            for column in &info.columns {
                if let Some(as_type) = known.get(column) {
                    step.columns.entry(column.clone()).or_insert(*as_type);
                }
            }
        }

        tables.schema_hash = Some(
            app.store
                .schema_hash(&tables.all())
                .map_err(|e| e.to_string())?,
        );
        let id = {
            let registry = read(&app.registry);
            let base = shape.contract_id(&request.method);
            (1..)
                .map(|n| if n == 1 { base.clone() } else { format!("{base}_{n}") })
                .find(|id| !registry.has(id))
                .unwrap_or(base)
        };
        let contract = Contract {
            id,
            version: 1,
            state: State::Active,
            route: Route {
                method: request.method.clone(),
                path: shape.template.clone(),
            },
            auth: Auth::User,
            input: plan.input,
            steps,
            output: plan.output,
            tables,
            provenance: Some(json!({
                "compiled_at": now(),
                "tud_op": plan.op_id,
                "ddl": plan.ddl,
                "hints": { "intent": hints.intent, "returns": hints.returns },
                "sample": { "path": shape.path, "query": shape.query, "body": request.body },
            })),
        };
        let endpoint = Endpoint::new(contract, &app.store).map_err(|e| format!("{e:#}"))?;

        let file = self.contracts.join(format!("{}.yaml", endpoint.contract.id));
        let text = serde_yaml_ng::to_string(&endpoint.contract).map_err(|e| e.to_string())?;
        let label = endpoint.contract.label();
        app.registry
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(endpoint)
            .map_err(|e| format!("{e:#}"))?;
        // The contract serves from memory either way; the file is what survives a restart.
        match std::fs::create_dir_all(&self.contracts).and_then(|_| std::fs::write(&file, text)) {
            Ok(()) => eprintln!(
                "tlb: compiled {} {} as {label} ({})",
                request.method,
                shape.template,
                file.display()
            ),
            Err(e) => eprintln!("tlb: compiled {label} but couldn't write {}: {e}", file.display()),
        }
        Ok(())
    }
}

fn read(registry: &std::sync::RwLock<crate::registry::Registry>) -> std::sync::RwLockReadGuard<'_, crate::registry::Registry> {
    registry.read().unwrap_or_else(|e| e.into_inner())
}

fn unavailable(e: CompileError) -> ApiError {
    eprintln!("tlb: compiling failed: {e}");
    match e {
        CompileError::Unavailable(_) => {
            ApiError::new(503, "compiler_unavailable", "The compiler can't be reached.")
        }
        CompileError::Failed(m) => ApiError::new(502, "compile_failed", m),
    }
}

/// What a request says about the endpoint it wants.
#[derive(Debug, PartialEq)]
struct Shape {
    /// The path with its ids replaced by parameters: `/todos/{id}`.
    template: String,
    /// The first fixed segment, which names what the route is about.
    entity: String,
    /// The fixed segments after the entity: `refund` in `/orders/{id}/refund`.
    action: Vec<String>,
    ends_with_id: bool,
    /// The names the SQL may bind, from the path, the query and the body.
    params: Vec<String>,
    path: Map<String, Value>,
    query: Map<String, Value>,
}

impl Shape {
    fn of(request: &Request) -> Result<Shape, ApiError> {
        let needs_rule = |m: &str| ApiError::new(422, "needs_rule", m);
        let segments: Vec<&str> = request.path.split('/').filter(|s| !s.is_empty()).collect();
        let mut template = String::new();
        let mut path = Map::new();
        let mut literals: Vec<String> = Vec::new();
        let last_id = segments.iter().rposition(|s| looks_like_id(s));
        for (i, segment) in segments.iter().enumerate() {
            template.push('/');
            if looks_like_id(segment) {
                // The last id is the thing itself; an earlier one is what it belongs to.
                let name = match (Some(i) == last_id, literals.last()) {
                    (false, Some(owner)) => format!("{}_id", owner.trim_end_matches('s')),
                    _ => "id".to_string(),
                };
                if path.contains_key(&name) {
                    return Err(needs_rule("The path has two ids with the same meaning."));
                }
                template.push_str(&format!("{{{name}}}"));
                let value = segment.parse::<i64>().map_or(Value::from(*segment), Value::from);
                path.insert(name, value);
            } else {
                let name = segment.replace('-', "_");
                if !is_name(&name) {
                    return Err(ApiError::unknown_route(&request.method, &request.path));
                }
                template.push_str(segment);
                literals.push(name);
            }
        }
        let Some(entity) = literals.first().cloned() else {
            return Err(needs_rule("The path doesn't name what the endpoint is about."));
        };

        let query: Map<String, Value> = request
            .query
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(v.as_str())))
            .collect();
        let body = match &request.body {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => return Err(needs_rule("A new endpoint's body must be a JSON object.")),
        };
        let mut seen = BTreeSet::new();
        let mut params = Vec::new();
        for name in path.keys().chain(query.keys()).chain(body.keys()) {
            if !is_name(name) || name.starts_with(AUTH_PREFIX) {
                return Err(ApiError::invalid_input(vec![json!({
                    "in": "request",
                    "at": name,
                    "message": "A field name must be letters, digits and _, and not start with auth_.",
                })]));
            }
            if !seen.insert(name) {
                return Err(needs_rule(&format!("{name} is sent in two places.")));
            }
            params.push(name.clone());
        }
        Ok(Shape {
            ends_with_id: last_id.is_some_and(|i| i + 1 == segments.len()),
            action: literals[1..].to_vec(),
            template,
            entity,
            params,
            path,
            query,
        })
    }

    /// `todos.create`, `todos.get`, `orders.refund`.
    fn contract_id(&self, method: &str) -> String {
        let verb = match (method, self.ends_with_id, self.action.is_empty()) {
            ("GET", true, true) => "get".to_string(),
            ("GET", false, true) => "list".to_string(),
            ("POST", false, true) => "create".to_string(),
            ("PATCH" | "PUT", true, true) => "update".to_string(),
            ("DELETE", true, true) => "delete".to_string(),
            ("GET" | "POST", _, false) => self.action.join("_"),
            _ => {
                let mut parts = vec![method.to_ascii_lowercase()];
                parts.extend(self.action.iter().cloned());
                parts.join("_")
            }
        };
        format!("{}.{verb}", self.entity)
    }
}

/// A number or a UUID: a segment that names one thing, not a kind of thing.
fn looks_like_id(segment: &str) -> bool {
    let digits = !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit());
    let uuid = segment.len() == 36
        && segment.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    digits || uuid
}

/// The properties these schemas call boolean. For a schema of a list, those of its items.
fn boolean_names(schemas: &[Option<&Value>]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for schema in schemas.iter().flatten() {
        let object = if schema["items"].is_object() {
            &schema["items"]
        } else {
            schema
        };
        let Some(properties) = object["properties"].as_object() else {
            continue;
        };
        for (name, property) in properties {
            let boolean = match &property["type"] {
                Value::String(t) => t == "boolean",
                Value::Array(ts) => ts.iter().any(|t| t == "boolean"),
                _ => false,
            };
            if boolean {
                names.insert(name.clone());
            }
        }
    }
    names
}

/// The time now, as `2026-12-04T10:12:44Z`.
fn now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since 1970 to a date, after Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, path: &str, body: Option<Value>) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            query: vec![("done".into(), "true".into())],
            body,
            user: Some(7.into()),
        }
    }

    #[test]
    fn reads_the_shape_of_a_request() {
        let s = Shape::of(&request("POST", "/todos", Some(json!({"title": "x"})))).unwrap();
        assert_eq!(s.template, "/todos");
        assert_eq!(s.entity, "todos");
        assert_eq!(s.params, ["done", "title"]);
        assert_eq!(s.contract_id("POST"), "todos.create");
        assert_eq!(s.contract_id("GET"), "todos.list");

        let s = Shape::of(&request("PATCH", "/todos/42", None)).unwrap();
        assert_eq!(s.template, "/todos/{id}");
        assert_eq!(s.path["id"], 42);
        assert_eq!(s.contract_id("PATCH"), "todos.update");
        assert_eq!(s.contract_id("GET"), "todos.get");
        assert_eq!(s.contract_id("DELETE"), "todos.delete");

        let s = Shape::of(&request("POST", "/orders/42/refund", None)).unwrap();
        assert_eq!(s.template, "/orders/{id}/refund");
        assert_eq!(s.contract_id("POST"), "orders.refund");

        let s = Shape::of(&request("GET", "/orders/42/lines/7", None)).unwrap();
        assert_eq!(s.template, "/orders/{order_id}/lines/{id}");
        assert_eq!(s.params, ["id", "order_id", "done"]);
        assert_eq!(s.contract_id("GET"), "orders.lines");

        let uuid = "/files/123e4567-e89b-12d3-a456-426614174000";
        let s = Shape::of(&request("GET", uuid, None)).unwrap();
        assert_eq!(s.template, "/files/{id}");
        assert!(s.path["id"].is_string());
    }

    #[test]
    fn refuses_requests_it_cannot_read() {
        let code = |r: Request| Shape::of(&r).unwrap_err().code;
        assert_eq!(code(request("GET", "/42", None)), "needs_rule");
        assert_eq!(code(request("POST", "/todos", Some(json!([1])))), "needs_rule");
        assert_eq!(code(request("POST", "/todos", Some(json!({"done": 1})))), "needs_rule");
        assert_eq!(code(request("POST", "/todos", Some(json!({"auth_user": 1})))), "invalid_input");
        assert_eq!(code(request("POST", "/todos", Some(json!({"a b": 1})))), "invalid_input");
        assert_eq!(code(request("GET", "/to dos", None)), "unknown_route");
    }

    #[test]
    fn finds_booleans_in_schemas() {
        let input = json!({"type": "object", "properties": {"done": {"type": "boolean"}, "title": {"type": "string"}}});
        let returns = json!({"type": "array", "items": {"properties": {"urgent": {"type": ["boolean", "null"]}}}});
        let names = boolean_names(&[Some(&input), None, Some(&returns)]);
        assert_eq!(names.into_iter().collect::<Vec<_>>(), ["done", "urgent"]);
    }

    #[test]
    fn writes_the_time() {
        let t = now();
        assert_eq!(t.len(), 20);
        assert!(t.starts_with("20") && t.ends_with('Z'));
    }
}
