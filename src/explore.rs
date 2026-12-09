//! Explore mode: a request no contract answers is compiled into one. The compiler designs the
//! tables and writes the SQL; this side decides whether the route may exist at all, builds the
//! brief, checks what comes back, registers the contract and writes it to a file.
//! docs/DESIGN.md, sections 6.2, 8 and 9.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::compiler::{CompileError, Compiler, Plan, Prepared};
use crate::contract::{AUTH_PREFIX, AUTH_ROLE, AUTH_USER, Auth, ColumnType, Contract, Route, State};
use crate::error::ApiError;
use crate::executor::{Drift, Request};
use crate::policy::{Kind, Rule};
use crate::registry::{Endpoint, is_name};
use crate::server::App;
use crate::verify::{self, SavedTest, Subject};

/// What TLB asks of every plan, sent ahead of the application's own rules.
const STANDING_RULES: &str = "Declare a column that holds true or false as BOOLEAN, not INTEGER (SQLite stores 1 and 0 either way). The backend answers a BOOLEAN column as true or false.";

/// Whether the request reads as a route of its own rather than as a call of `endpoint`:
/// `/todos/summary` when only `/todos/{id}` exists. A word where an id goes is a name.
pub fn is_another_route(request: &Request, endpoint: &Endpoint) -> bool {
    Shape::of(request)
        .ok()
        .and_then(|shape| crate::registry::Template::parse(&shape.template).ok())
        .is_some_and(|template| !template.same_shape(&endpoint.template))
}

thread_local! {
    /// Whether the call this thread is serving asked the compiler for anything, which makes
    /// its time the model's and not the endpoint's.
    static ASKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the compiler was asked on this thread since the last time this was called.
pub fn asked() -> bool {
    ASKED.with(|asked| asked.replace(false))
}

/// What a client may say about a call beyond the call itself.
#[derive(Debug, Clone, Default)]
pub struct Hints {
    /// One sentence on what the call should do.
    pub intent: Option<String>,
    /// The JSON Schema of the response it expects.
    pub returns: Option<Value>,
    /// The name is meant, however much it looks like a slip for another.
    pub create: bool,
}

pub struct Explore {
    pub compiler: Box<dyn Compiler>,
    /// Where contracts are written.
    pub contracts: PathBuf,
    /// Where the test of each contract is written.
    pub tests: PathBuf,
    /// Server-side rules in plain language, read fresh for each compilation.
    pub rules: PathBuf,
    /// How long a refused route is answered from memory, without asking the compiler again.
    pub refusal_ttl: Duration,
    /// The most compilations one caller may start in a minute.
    pub compiles_per_minute: usize,
    /// One compilation at a time.
    lock: Mutex<()>,
    refused: Mutex<HashMap<String, (Instant, ApiError)>>,
    recent: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl Explore {
    /// `dir` is the application's `tlb` folder.
    pub fn new(compiler: Box<dyn Compiler>, dir: PathBuf) -> Explore {
        Explore {
            compiler,
            contracts: dir.join("contracts"),
            tests: dir.join("tests"),
            rules: dir.join("app.md"),
            refusal_ttl: Duration::from_secs(60),
            compiles_per_minute: 30,
            lock: Mutex::new(()),
            refused: Mutex::default(),
            recent: Mutex::default(),
        }
    }

    /// Compiles a contract for `request`, which no contract answers, and registers it. The
    /// request itself is then served like any other.
    pub fn compile(&self, app: &App, request: &Request, hints: &Hints) -> Result<(), ApiError> {
        let shape = Shape::of(request)?;
        self.make(app, request, hints, shape, None)
    }

    /// Extends the contract that answers `request` to take the fields it doesn't know yet,
    /// keeping everything its callers rely on.
    pub fn extend(&self, app: &App, request: &Request, hints: &Hints) -> Result<(), ApiError> {
        let (shape, previous) = {
            let registry = read(&app.registry);
            let (endpoint, path_values) = registry
                .find(&request.method, &request.path)
                .ok_or_else(|| ApiError::unknown_route(&request.method, &request.path))?;
            // The compiler writes statements; what a person wrote as a script is theirs to grow.
            if endpoint.contract.steps.iter().any(|s| s.script.is_some()) {
                return Err(ApiError::new(
                    422,
                    "unsupported",
                    format!(
                        "{} has a script, so it is extended by editing it, not by a request.",
                        endpoint.contract.label()
                    ),
                ));
            }
            (Shape::within(request, endpoint, path_values)?, endpoint.contract.clone())
        };
        self.make(app, request, hints, shape, Some(previous))
    }

    fn make(
        &self,
        app: &App,
        request: &Request,
        hints: &Hints,
        shape: Shape,
        previous: Option<Contract>,
    ) -> Result<(), ApiError> {
        // Everything up to the lock is decided without the compiler, and so without a model.
        if previous.is_none()
            && !hints.create
            && let Some(path) = self.probably_meant(app, request, &shape)
        {
            return Err(ApiError {
                did_you_mean: Some(path),
                ..ApiError::unknown_route(&request.method, &request.path)
            });
        }
        let kind = Kind::of(&request.method, !shape.path.is_empty());
        let Some(rule) = app.policy.rule(&shape.entity, kind) else {
            eprintln!(
                "tlb: refused to compile {} {}: the policy doesn't allow it",
                request.method, shape.template
            );
            return Err(ApiError::forbidden("The policy doesn't allow this."));
        };
        // A new route is made for a caller, even one that will be open to everyone.
        if request.user.is_none() {
            return Err(ApiError::unauthenticated());
        }
        request.allowed_by(&rule.auth)?;
        // A request with other fields is another question, and may get another answer.
        let key = format!("{} {} {}", request.method, shape.template, shape.params.join(","));
        if let Some(refusal) = self.refused_recently(&key) {
            return Err(refusal);
        }

        let _one_at_a_time = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        // Someone else may have compiled this route, or extended it, while we waited.
        let previous = match previous {
            None if read(&app.registry)
                .find(&request.method, &request.path)
                .is_some_and(|(endpoint, _)| !is_another_route(request, endpoint)) =>
            {
                return Ok(());
            }
            None => None,
            Some(_) => {
                let registry = read(&app.registry);
                let Some((endpoint, _)) = registry.find(&request.method, &request.path) else {
                    return Err(ApiError::unknown_route(&request.method, &request.path));
                };
                if Drift::of(endpoint, request).unknown.is_empty() {
                    return Ok(());
                }
                Some(endpoint.contract.clone())
            }
        };
        self.count(request)?;
        // Served writes wait: the compiler holds the database's write lock while it works, and
        // undoing a failed compilation must not discard a row written meanwhile.
        let _no_writes = app.gate.write().unwrap_or_else(|e| e.into_inner());

        let brief = self.brief(app, request, hints, &shape, &rule, previous.as_ref());
        ASKED.with(|asked| asked.set(true));
        let plan = match self.compiler.prepare(&brief).map_err(unavailable)? {
            Prepared::Plan(plan) => plan,
            Prepared::Refuse(r) => {
                let refusal = match r.reason.as_str() {
                    "duplicate" => {
                        let mut e = ApiError::unknown_route(&request.method, &request.path);
                        if let Some(table) = &r.same_as {
                            e.message = format!("{} {}", e.message, r.message);
                            e.did_you_mean = Some(format!("/{table}"));
                        }
                        e
                    }
                    "ambiguous" => ApiError::new(422, "needs_rule", r.message),
                    _ => ApiError::new(422, "unsupported", r.message),
                };
                return Err(self.remember(key, refusal));
            }
        };
        let op_id = plan.op_id;
        let changed_schema = !plan.ddl.is_empty();
        let registered = self.register(app, request, hints, &shape, &rule, plan, previous);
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
        registered.map_err(|reason| self.remember(key, ApiError::new(422, "compile_failed", reason)))
    }

    /// The path that was probably meant, when the request names something unknown that is a
    /// letter or two away from something known. A typo shouldn't become a table.
    fn probably_meant(&self, app: &App, request: &Request, shape: &Shape) -> Option<String> {
        let registry = read(&app.registry);
        let known: BTreeSet<String> = registry
            .endpoints()
            .iter()
            .filter_map(|e| e.template.first_literal().map(String::from))
            .chain(app.policy.entity.keys().cloned())
            .collect();
        let asked = request.path.split('/').find(|s| !s.is_empty())?;
        if known.iter().any(|k| k == asked || k.replace('-', "_") == shape.entity) {
            return None;
        }
        let (distance, meant) = known
            .iter()
            .map(|k| (edit_distance(k, asked), k))
            .min()?;
        if distance > 2 || distance * 2 >= asked.chars().count() {
            return None;
        }
        let rest = request.path.trim_start_matches('/').split_once('/').map(|(_, r)| r);
        Some(match rest {
            Some(rest) if !rest.is_empty() => format!("/{meant}/{rest}"),
            _ => format!("/{meant}"),
        })
    }

    fn refused_recently(&self, key: &str) -> Option<ApiError> {
        let mut refused = self.refused.lock().unwrap_or_else(|e| e.into_inner());
        refused.retain(|_, (at, _)| at.elapsed() < self.refusal_ttl);
        refused.get(key).map(|(_, e)| e.clone())
    }

    /// Keeps a refusal, so that asking again straight away costs nothing.
    fn remember(&self, key: String, refusal: ApiError) -> ApiError {
        self.refused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, (Instant::now(), refusal.clone()));
        refusal
    }

    /// Counts a compilation against its caller, and refuses one too many.
    fn count(&self, request: &Request) -> Result<(), ApiError> {
        let caller = request.user.as_ref().map(Value::to_string).unwrap_or_default();
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let mine = recent.entry(caller).or_default();
        while mine.front().is_some_and(|at| at.elapsed() >= Duration::from_secs(60)) {
            mine.pop_front();
        }
        if mine.len() >= self.compiles_per_minute {
            return Err(ApiError::new(
                429,
                "too_many_compilations",
                "Too many new endpoints in a minute. Try again shortly.",
            ));
        }
        mine.push_back(Instant::now());
        Ok(())
    }

    fn brief(
        &self,
        app: &App,
        request: &Request,
        hints: &Hints,
        shape: &Shape,
        rule: &Rule,
        previous: Option<&Contract>,
    ) -> Value {
        let related: Vec<Value> = read(&app.registry)
            .endpoints()
            .iter()
            .filter(|e| e.template.entity().as_deref() == Some(shape.entity.as_str()))
            .filter(|e| previous.is_none_or(|p| p.id != e.contract.id))
            .map(|e| {
                let c = &e.contract;
                json!({ "route": c.route, "steps": c.steps, "input": c.input, "output": c.output })
            })
            .collect();
        let mut params = shape.params.clone();
        if rule.auth != Auth::Public {
            params.push(AUTH_USER.to_string());
            params.push(AUTH_ROLE.to_string());
        }
        let mut policy = json!({ "entity": shape.entity });
        if let Some(column) = &rule.scoped_by {
            policy["owner_column"] = column.as_str().into();
        }
        let mut brief = json!({
            "route": { "method": request.method, "path": shape.template },
            "sample": {
                "path": shape.path,
                "query": shape.query,
                "body": request.body,
            },
            "params": params,
            "hints": { "intent": hints.intent, "returns": hints.returns },
            "policy": policy,
            "related": related,
        });
        if let Some(c) = previous {
            brief["extend"] =
                json!({ "route": c.route, "steps": c.steps, "input": c.input, "output": c.output });
        }
        let own = std::fs::read_to_string(&self.rules).unwrap_or_default();
        // Told up front, so a plan isn't written only to be refused for it.
        let private: Vec<String> = app
            .policy
            .entity
            .iter()
            .flat_map(|(table, e)| e.private.iter().map(move |c| format!("{table}.{c}")))
            .collect();
        let mut standing = STANDING_RULES.to_string();
        if !private.is_empty() {
            standing.push_str(&format!(
                " These columns are private: no statement may read, write or return them, and a request that needs one must be refused as unsupported: {}.",
                private.join(", ")
            ));
        }
        brief["rules"] = format!("{standing}\n\n{}", own.trim()).trim().into();
        brief
    }

    /// Makes a contract of the plan, puts it through the gates and adds it.
    #[allow(clippy::too_many_arguments)]
    fn register(
        &self,
        app: &App,
        request: &Request,
        hints: &Hints,
        shape: &Shape,
        rule: &Rule,
        plan: Plan,
        previous: Option<Contract>,
    ) -> Result<(), String> {
        // The compiler is asked for statements. Anything else in a plan wasn't asked for.
        if plan.steps.iter().any(|s| s.script.is_some() || s.run != crate::contract::Run::Turn) {
            return Err("the plan has a script, and the compiler writes only statements".into());
        }
        let plan_ddl_empty = plan.ddl.is_empty();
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
        verify::check(&Subject {
            policy: &app.policy,
            entity: &shape.entity,
            rule,
            steps: &steps,
            infos: &infos,
            ddl: &plan.ddl,
            sample: request,
        })?;
        for (step, info) in steps.iter_mut().zip(&infos) {
            // What the schema says comes first.
            for column in &info.booleans {
                step.columns.entry(column.clone()).or_insert(ColumnType::Boolean);
            }
            // A name says nothing about a count: `done` in a summary is how many are done.
            for column in &info.plain {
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
        let id = match &previous {
            Some(p) => p.id.clone(),
            None => {
                let registry = read(&app.registry);
                let base = shape.contract_id(&request.method);
                (1..)
                    .map(|n| if n == 1 { base.clone() } else { format!("{base}_{n}") })
                    .find(|id| !registry.has(id))
                    .unwrap_or(base)
            }
        };
        let made = json!({
            "compiled_at": now(),
            "tud_op": plan.op_id,
            "ddl": plan.ddl,
            "hints": { "intent": hints.intent, "returns": hints.returns },
            "sample": { "path": shape.path, "query": shape.query, "body": request.body },
        });
        // An extension keeps where the contract came from and adds itself to the story.
        let provenance = match previous.as_ref().and_then(|p| p.provenance.clone()) {
            Some(mut story) if story.is_object() => {
                match story["extensions"].as_array_mut() {
                    Some(list) => list.push(made),
                    None => story["extensions"] = json!([made]),
                }
                story
            }
            _ if previous.is_some() => json!({ "extensions": [made] }),
            _ => made,
        };
        let contract = Contract {
            id,
            version: previous.as_ref().map_or(1, |p| p.version),
            revision: previous.as_ref().map_or(0, |p| p.revision + 1),
            state: State::Active,
            route: Route {
                method: request.method.clone(),
                path: shape.template.clone(),
            },
            auth: rule.auth.clone(),
            input: plan.input,
            steps,
            output: plan.output,
            tables,
            provenance: Some(provenance),
        };
        let changed_schema = !plan_ddl_empty;
        let endpoint = Endpoint::new(contract, &app.store).map_err(|e| format!("{e:#}"))?;
        // The next gate runs the plan: someone who owns nothing sends the same request.
        verify::isolated(&app.store, &app.policy, &endpoint, request)?;

        // Gate 6: what the contract's callers rely on is still there, and so is what the
        // callers of every other contract on the changed tables rely on.
        if let Some(old) = &previous {
            let old = Endpoint::new(old.clone(), &app.store).map_err(|e| {
                format!("the contract as it was no longer fits the database: {e:#}")
            })?;
            let tests = verify::tests_of(&self.tests, &old.contract.id);
            verify::compatible(&old, &endpoint, &tests, &app.store, &app.policy)?;
        }
        let neighbours = if changed_schema {
            self.neighbours(app, &endpoint.contract.id)?
        } else {
            Vec::new()
        };

        let id = endpoint.contract.id.clone();
        let label = endpoint.contract.label();
        let revision = endpoint.contract.revision;
        let mut written = self.write(&endpoint.contract);
        {
            let mut registry = app.registry.write().unwrap_or_else(|e| e.into_inner());
            match previous {
                Some(_) => registry.replace(endpoint),
                None => registry.insert(endpoint),
            }
            .map_err(|e| format!("{e:#}"))?;
            for neighbour in neighbours {
                written = written.and(self.write(&neighbour.contract));
                registry.replace(neighbour).map_err(|e| format!("{e:#}"))?;
            }
            // The contract serves from memory either way; the files are what survive a restart.
            let description = crate::openapi::document(&registry, &app.store);
            written = written.and(
                serde_yaml_ng::to_string(&description)
                    .map_err(std::io::Error::other)
                    .and_then(|text| std::fs::write(self.contracts.with_file_name("openapi.yaml"), text)),
            );
        }
        let test = SavedTest::of(&id, request);
        let name = match revision {
            0 => format!("{id}.test.yaml"),
            r => format!("{id}.r{r}.test.yaml"),
        };
        let written = written
            .and_then(|_| std::fs::create_dir_all(&self.tests))
            .and_then(|_| {
                let text = serde_yaml_ng::to_string(&test).map_err(std::io::Error::other)?;
                std::fs::write(self.tests.join(name), text)
            });
        let verb = if revision == 0 { "compiled" } else { "extended" };
        match written {
            Ok(()) => eprintln!("tlb: {verb} {} {} as {label}", request.method, shape.template),
            Err(e) => eprintln!("tlb: {verb} {label} but couldn't write its files: {e}"),
        }
        Ok(())
    }

    fn write(&self, contract: &Contract) -> std::io::Result<()> {
        let text = serde_yaml_ng::to_string(contract).map_err(std::io::Error::other)?;
        std::fs::create_dir_all(&self.contracts)?;
        std::fs::write(self.contracts.join(format!("{}.yaml", contract.id)), text)
    }

    /// The other contracts whose tables just changed, checked again and ready to take the
    /// place of themselves: each still prepares, and still passes the tests it was made with.
    /// One that doesn't is a caller the change would break.
    fn neighbours(&self, app: &App, changed: &str) -> Result<Vec<Endpoint>, String> {
        let registry = read(&app.registry);
        let mut fresh = Vec::new();
        for endpoint in registry.endpoints() {
            let c = &endpoint.contract;
            let Some(hash) = &c.tables.schema_hash else {
                continue;
            };
            let now = app.store.schema_hash(&c.tables.all()).map_err(|e| e.to_string())?;
            if c.id == changed || now == *hash {
                continue;
            }
            let breaks = |why: String| format!("the change would break {}: {why}", c.label());
            let mut contract = c.clone();
            contract.tables.schema_hash = Some(now);
            let again = Endpoint::new(contract, &app.store).map_err(|e| breaks(format!("{e:#}")))?;
            for test in verify::tests_of(&self.tests, &c.id) {
                test.run_on(&again, &app.store, &app.policy).map_err(breaks)?;
            }
            fresh.push(again);
        }
        Ok(fresh)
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

/// How many letters have to change, be added or be dropped to make one word the other.
fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(x != y)).min(above + 1).min(row[j] + 1);
            diagonal = above;
        }
    }
    row[b.len()]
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

    /// The shape of a request to a contract that exists: the contract's own path and names,
    /// and whatever the request sends beyond them.
    fn within(
        request: &Request,
        endpoint: &Endpoint,
        path_values: BTreeMap<String, String>,
    ) -> Result<Shape, ApiError> {
        let mut shape = Shape::of(request)?;
        shape.template = endpoint.contract.route.path.clone();
        shape.entity = endpoint.template.entity().unwrap_or(shape.entity);
        shape.path = path_values
            .into_iter()
            .map(|(name, text)| (name, crate::auth::Caller::id(&text)))
            .collect();
        let mut params: Vec<String> = endpoint
            .template
            .params()
            .map(String::from)
            .chain(endpoint.query.properties.keys().cloned())
            .chain(endpoint.body.properties.keys().cloned())
            .collect();
        let sent: Vec<&String> = shape.query.keys().collect();
        let body = request.body.as_ref().and_then(Value::as_object);
        for name in sent.into_iter().chain(body.into_iter().flat_map(|b| b.keys())) {
            if !params.contains(name) {
                params.push(name.clone());
            }
        }
        shape.params = params;
        Ok(shape)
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
            role: None,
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
    fn counts_letters_apart() {
        assert_eq!(edit_distance("todos", "todos"), 0);
        assert_eq!(edit_distance("todos", "todoss"), 1);
        assert_eq!(edit_distance("todos", "todo"), 1);
        assert_eq!(edit_distance("todos", "tdoos"), 2);
        assert_eq!(edit_distance("todos", "orders"), 4);
        assert_eq!(edit_distance("", "abc"), 3);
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
