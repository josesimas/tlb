//! The contracts in a folder, checked against the database when they are loaded, and the
//! lookup from a request's method and path to the contract that answers it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use jsonschema::Validator;
use serde_json::Value;

use crate::contract::{AUTH_PREFIX, AUTH_ROLE, AUTH_USER, Auth, Contract, Expect, Run};
use crate::store::SqliteStore;

/// A path template such as `/todos/{id}`.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq)]
enum Segment {
    Literal(String),
    Param(String),
}

impl Template {
    pub fn parse(path: &str) -> Result<Template> {
        if !path.starts_with('/') {
            bail!("the path {path:?} must start with /");
        }
        let mut names = BTreeSet::new();
        let segments = split(path)
            .map(|s| {
                match s.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                    Some(name) if is_name(name) => {
                        if !names.insert(name.to_string()) {
                            bail!("the path {path:?} uses {{{name}}} twice");
                        }
                        Ok(Segment::Param(name.to_string()))
                    }
                    Some(name) => bail!("{name:?} in the path {path:?} isn't a parameter name"),
                    None if s.contains(['{', '}']) => {
                        bail!("a parameter must be a whole segment of the path {path:?}")
                    }
                    None => Ok(Segment::Literal(s.to_string())),
                }
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Template { segments })
    }

    pub fn params(&self) -> impl Iterator<Item = &str> {
        self.segments.iter().filter_map(|s| match s {
            Segment::Param(name) => Some(name.as_str()),
            Segment::Literal(_) => None,
        })
    }

    /// The values of the parameters if `path` fits.
    pub fn matches(&self, path: &str) -> Option<BTreeMap<String, String>> {
        let parts: Vec<&str> = split(path).collect();
        if parts.len() != self.segments.len() {
            return None;
        }
        let mut values = BTreeMap::new();
        for (segment, part) in self.segments.iter().zip(parts) {
            let part = percent_decode(part)?;
            match segment {
                Segment::Literal(text) if *text == part => {}
                Segment::Literal(_) => return None,
                Segment::Param(name) => {
                    values.insert(name.clone(), part);
                }
            }
        }
        Some(values)
    }

    /// What the route is about, as a table would be called: the first fixed segment.
    pub fn entity(&self) -> Option<String> {
        self.first_literal().map(|s| s.replace('-', "_"))
    }

    /// The first fixed segment, which names what the route is about.
    pub fn first_literal(&self) -> Option<&str> {
        self.segments.iter().find_map(|s| match s {
            Segment::Literal(text) => Some(text.as_str()),
            Segment::Param(_) => None,
        })
    }

    fn literals(&self) -> usize {
        self.segments
            .iter()
            .filter(|s| matches!(s, Segment::Literal(_)))
            .count()
    }

    /// Two templates that some path fits both of, whatever the parameters are called.
    pub fn same_shape(&self, other: &Template) -> bool {
        self.segments.len() == other.segments.len()
            && self.segments.iter().zip(&other.segments).all(|pair| match pair {
                (Segment::Literal(a), Segment::Literal(b)) => a == b,
                (Segment::Param(_), Segment::Param(_)) => true,
                _ => false,
            })
    }
}

/// The segments of a path. A slash at the end doesn't count.
fn split(path: &str) -> impl Iterator<Item = &str> {
    path.trim_start_matches('/')
        .trim_end_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
}

/// Letters, digits and `_`, not starting with a digit: something SQL can bind.
pub fn is_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `%41` becomes `A`. None if the result isn't text.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// One of the three places input comes from, with its schema ready to use.
pub struct Part {
    pub validator: Option<Validator>,
    /// The parameters it declares, each with its schema.
    pub properties: BTreeMap<String, Value>,
}

impl Part {
    fn new(schema: Option<&Value>, what: &str) -> Result<Part> {
        let Some(schema) = schema else {
            return Ok(Part {
                validator: None,
                properties: BTreeMap::new(),
            });
        };
        if schema["type"] != "object" {
            bail!("input.{what} must be a schema with `type: object`");
        }
        let validator = jsonschema::validator_for(schema)
            .map_err(|e| anyhow!("input.{what} isn't a valid JSON Schema: {e}"))?;
        let properties = schema["properties"]
            .as_object()
            .map(|p| p.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        Ok(Part {
            validator: Some(validator),
            properties,
        })
    }
}

/// A contract that passed its checks and can answer requests.
pub struct Endpoint {
    pub contract: Contract,
    pub template: Template,
    pub path: Part,
    pub query: Part,
    pub body: Part,
    /// None of its steps writes, so it runs on a read-only connection.
    pub read_only: bool,
    /// Whether the tables still look as they did when the contract was written. None: the
    /// contract doesn't say how they looked.
    pub schema_current: Option<bool>,
}

#[derive(Default)]
pub struct Registry {
    endpoints: Vec<Endpoint>,
}

impl Registry {
    /// Loads every `.yaml` and `.yml` file in `dir`. Any contract that doesn't hold up against
    /// the database stops the load, naming the file.
    pub fn load(dir: &Path, store: &SqliteStore) -> Result<Registry> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .with_context(|| format!("no contracts folder at {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"))
            })
            .collect();
        files.sort();
        let mut registry = Registry::default();
        for file in files {
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("can't read {}", file.display()))?;
            let contract: Contract = serde_yaml_ng::from_str(&text)
                .with_context(|| format!("{} isn't a contract", file.display()))?;
            registry
                .add(contract, store)
                .with_context(|| format!("in {}", file.display()))?;
        }
        Ok(registry)
    }

    /// Checks a contract and adds it.
    pub fn add(&mut self, contract: Contract, store: &SqliteStore) -> Result<()> {
        self.insert(Endpoint::new(contract, store)?)
    }

    /// Adds a contract that was checked, unless another already answers its route.
    pub fn insert(&mut self, endpoint: Endpoint) -> Result<()> {
        let c = &endpoint.contract;
        for other in &self.endpoints {
            if other.contract.id == c.id {
                bail!("there are two contracts called {}", c.id);
            }
            if other.contract.route.method == c.route.method
                && other.template.same_shape(&endpoint.template)
            {
                bail!(
                    "{} and {} both answer {} {}",
                    other.contract.id,
                    c.id,
                    c.route.method,
                    c.route.path
                );
            }
        }
        self.endpoints.push(endpoint);
        Ok(())
    }

    /// Puts a newer form of a contract in the place of the one with its id.
    pub fn replace(&mut self, endpoint: Endpoint) -> Result<()> {
        let Some(old) = self
            .endpoints
            .iter_mut()
            .find(|e| e.contract.id == endpoint.contract.id)
        else {
            bail!("there is no contract called {}", endpoint.contract.id);
        };
        if old.contract.route.method != endpoint.contract.route.method
            || !old.template.same_shape(&endpoint.template)
        {
            bail!("{} can't move to another route", endpoint.contract.id);
        }
        *old = endpoint;
        Ok(())
    }

    /// Whether a contract has this id.
    pub fn has(&self, id: &str) -> bool {
        self.endpoints.iter().any(|e| e.contract.id == id)
    }

    pub fn endpoints(&self) -> &[Endpoint] {
        &self.endpoints
    }

    /// The contract that answers `method path`, with the values of its path parameters. A
    /// template with more fixed segments wins, so `/todos/mine` is found before `/todos/{id}`.
    pub fn find(&self, method: &str, path: &str) -> Option<(&Endpoint, BTreeMap<String, String>)> {
        self.endpoints
            .iter()
            .filter(|e| e.contract.state.served() && e.contract.route.method == method)
            .filter_map(|e| e.template.matches(path).map(|values| (e, values)))
            .max_by_key(|(e, _)| e.template.literals())
    }
}

impl Endpoint {
    /// Checks a contract against the database: its statements prepare under the guard and bind
    /// only what exists, and its output names only what the steps give.
    pub fn new(mut contract: Contract, store: &SqliteStore) -> Result<Endpoint> {
        contract.route.method = contract.route.method.to_ascii_uppercase();
        check(contract, store)
    }
}

fn check(contract: Contract, store: &SqliteStore) -> Result<Endpoint> {
    let c = &contract;
    if !is_name(&c.id.replace(['.', '-'], "_")) {
        bail!("{:?} isn't a contract id (use letters, digits, dots)", c.id);
    }
    let template = Template::parse(&c.route.path)?;
    let path = Part::new(c.input.path.as_ref(), "path")?;
    let query = Part::new(c.input.query.as_ref(), "query")?;
    let body = Part::new(c.input.body.as_ref(), "body")?;

    // Every parameter has one source, and none of them is the gateway's.
    let mut inputs: BTreeSet<String> = BTreeSet::new();
    let in_template: BTreeSet<&str> = template.params().collect();
    if path.validator.is_some() {
        let declared: BTreeSet<&str> = path.properties.keys().map(String::as_str).collect();
        if declared != in_template {
            bail!("input.path must describe exactly the parameters of {}", c.route.path);
        }
    }
    for name in in_template {
        inputs.insert(name.to_string());
    }
    for (what, part) in [("query", &query), ("body", &body)] {
        for name in part.properties.keys() {
            if !is_name(name) {
                bail!("input.{what}.{name} can't be bound: use letters, digits and _");
            }
            if !inputs.insert(name.clone()) {
                bail!("the parameter {name} comes from two places");
            }
        }
    }
    if let Some(name) = inputs.iter().find(|n| n.starts_with(AUTH_PREFIX)) {
        bail!("the input {name} is reserved: names starting with {AUTH_PREFIX} belong to the gateway");
    }

    // Steps: each prepares under the guard and binds only what exists by then.
    if c.steps.is_empty() {
        bail!("a contract needs at least one step");
    }
    let mut available = inputs;
    if c.auth != Auth::Public {
        available.insert(AUTH_USER.to_string());
        available.insert(AUTH_ROLE.to_string());
    }
    let scripted = c.steps.iter().any(|s| s.script.is_some());
    for step in &c.steps {
        match (&step.script, step.sql.trim().is_empty()) {
            (Some(_), false) => bail!("step {} has both sql and a script", step.name),
            (None, true) => bail!("step {} has neither sql nor a script", step.name),
            (Some(_), true) if step.run == Run::Called => {
                bail!("step {} is a script, and only a statement can be called", step.name)
            }
            (Some(source), true) => crate::script::check(source)
                .map_err(|e| anyhow!("the script of step {} isn't JavaScript: {e}", step.name))?,
            (None, false) if step.run == Run::Called && !scripted => {
                bail!("step {} is only run when called, and no script is there to call it", step.name)
            }
            (None, false) => {}
        }
    }
    let infos = store.check(&c.steps).map_err(|e| anyhow!("{e}"))?;
    // What the output may refer to: a step's name, and for a statement its columns.
    let mut steps: BTreeMap<&str, (Expect, Option<&[String]>)> = BTreeMap::new();
    let mut names = BTreeSet::new();
    for (step, info) in c.steps.iter().zip(&infos) {
        if !is_name(&step.name) {
            bail!("{:?} isn't a step name", step.name);
        }
        if !names.insert(step.name.as_str()) {
            bail!("two steps are called {}", step.name);
        }
        for param in &info.params {
            // A called statement gets its values from the script, whatever they are called;
            // the caller is still the gateway's to say.
            if step.run == Run::Called && !param.starts_with(AUTH_PREFIX) {
                continue;
            }
            if !available.contains(param) {
                if param == AUTH_USER || param == AUTH_ROLE {
                    bail!("step {} binds :{param}, but the contract is public", step.name);
                }
                bail!("step {} binds :{param}, which nothing provides", step.name);
            }
        }
        for column in step.columns.keys() {
            if !info.columns.contains(column) {
                bail!("step {} has no column {column}", step.name);
            }
        }
        if step.run == Run::Called {
            continue;
        }
        if step.script.is_some() {
            // Whatever the script returns: an object, as far as the output can tell.
            steps.insert(&step.name, (Expect::One, None));
            continue;
        }
        if matches!(step.expect, Expect::One | Expect::Optional) {
            for column in &info.columns {
                available.insert(format!("{}_{column}", step.name));
            }
        }
        steps.insert(&step.name, (step.expect, Some(&info.columns)));
    }
    if c.route.method == "GET" && infos.iter().any(|i| !i.read_only) {
        bail!("a GET contract may only read");
    }
    check_output(&c.output.body, &steps)?;
    if !(100..600).contains(&c.output.status) {
        bail!("{} isn't an HTTP status", c.output.status);
    }

    let tables = c.tables.all();
    let schema_current = match &c.tables.schema_hash {
        Some(hash) => Some(store.schema_hash(&tables).map_err(|e| anyhow!("{e}"))? == *hash),
        None => None,
    };
    Ok(Endpoint {
        read_only: infos.iter().all(|i| i.read_only),
        schema_current,
        template,
        path,
        query,
        body,
        contract,
    })
}

/// Every `$step` and `$step.column` in the output names something a step gives.
fn check_output(body: &Value, steps: &BTreeMap<&str, (Expect, Option<&[String]>)>) -> Result<()> {
    match body {
        Value::String(s) => {
            let Some((step, column)) = reference(s) else {
                return Ok(());
            };
            let Some((expect, columns)) = steps.get(step) else {
                bail!("the output refers to ${step}, and no step that runs in its turn has that name");
            };
            if let Some(column) = column {
                if !matches!(expect, Expect::One | Expect::Optional) {
                    bail!("${step}.{column} needs step {step} to give a single row");
                }
                if columns.is_some_and(|columns| !columns.iter().any(|c| c == column)) {
                    bail!("the output refers to ${step}.{column}, and the step has no such column");
                }
            }
            Ok(())
        }
        Value::Array(items) => items.iter().try_for_each(|v| check_output(v, steps)),
        Value::Object(map) => map.values().try_for_each(|v| check_output(v, steps)),
        _ => Ok(()),
    }
}

/// `$step` or `$step.column`, if the string is a reference.
pub fn reference(s: &str) -> Option<(&str, Option<&str>)> {
    let rest = s.strip_prefix('$')?;
    if rest.starts_with('$') {
        return None;
    }
    Some(match rest.split_once('.') {
        Some((step, column)) => (step, Some(column)),
        None => (rest, None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::database;

    fn contract(yaml: &str) -> Contract {
        serde_yaml_ng::from_str(yaml).unwrap()
    }

    const LIST: &str = "
id: todos.list
match:
  method: get
  path: /todos
steps:
  - name: rows
    sql: SELECT id, title FROM todos WHERE owner_id = :auth_user
output: { body: $rows }
";

    #[test]
    fn templates_match_paths() {
        let t = Template::parse("/todos/{id}").unwrap();
        assert_eq!(t.matches("/todos/42").unwrap()["id"], "42");
        assert_eq!(t.matches("/todos/a%20b/").unwrap()["id"], "a b");
        assert!(t.matches("/todos").is_none());
        assert!(t.matches("/todos/1/2").is_none());
        assert!(t.matches("/todos/%zz").is_none());
        assert!(Template::parse("todos").is_err());
        assert!(Template::parse("/todos/{id}/x/{id}").is_err());
        assert!(Template::parse("/todos/x{id}").is_err());
    }

    #[test]
    fn finds_the_most_specific_contract() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let mut r = Registry::default();
        r.add(contract(LIST), &store).unwrap();
        r.add(
            contract(&LIST.replace("todos.list", "todos.get").replace("/todos", "/todos/{id}")),
            &store,
        )
        .unwrap();
        r.add(
            contract(&LIST.replace("todos.list", "todos.mine").replace("/todos", "/todos/mine")),
            &store,
        )
        .unwrap();
        assert_eq!(r.find("GET", "/todos").unwrap().0.contract.id, "todos.list");
        assert_eq!(r.find("GET", "/todos/7").unwrap().0.contract.id, "todos.get");
        assert_eq!(r.find("GET", "/todos/mine").unwrap().0.contract.id, "todos.mine");
        assert!(r.find("POST", "/todos").is_none());
        assert!(r.find("GET", "/todoss").is_none());
        assert!(r.find("GET", "/todos").unwrap().0.read_only);
    }

    #[test]
    fn refuses_contracts_that_do_not_hold_up() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let cases = [
            // What is changed in a good contract, and what the complaint must mention.
            (LIST.replace(":auth_user", ":whoever"), "nothing provides"),
            (LIST.replace("FROM todos", "FROM nowhere"), "no such table"),
            (
                LIST.replace("SELECT id, title FROM todos WHERE owner_id", "SELECT value FROM _tud_meta WHERE key"),
                "not allowed",
            ),
            (LIST.replace("$rows", "$other"), "runs in its turn has that name"),
            (LIST.replace("$rows", "$rows.id"), "single row"),
            (
                LIST.replace("SELECT id, title FROM todos WHERE", "DELETE FROM todos WHERE"),
                "may only read",
            ),
            (
                format!("{LIST}auth: public\n"),
                "the contract is public",
            ),
            (
                format!("{LIST}input: {{ query: {{ type: object, properties: {{ auth_user: {{}} }} }} }}\n"),
                "reserved",
            ),
            (
                format!("{LIST}input: {{ query: {{ type: string }} }}\n"),
                "type: object",
            ),
        ];
        for (yaml, complaint) in cases {
            let mut r = Registry::default();
            let e = r.add(contract(&yaml), &store).unwrap_err();
            assert!(format!("{e:#}").contains(complaint), "{complaint}: {e:#}");
        }
        let mut r = Registry::default();
        r.add(contract(LIST), &store).unwrap();
        let twice = r.add(contract(&LIST.replace("todos.list", "other")), &store);
        assert!(format!("{:#}", twice.unwrap_err()).contains("both answer"));
    }

    #[test]
    fn notices_a_layout_that_moved() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let hash = store.schema_hash(&["todos".into()]).unwrap();
        let mut r = Registry::default();
        r.add(
            contract(&format!("{LIST}tables: {{ reads: [todos], schema_hash: {hash} }}\n")),
            &store,
        )
        .unwrap();
        r.add(
            contract(
                &format!("{LIST}tables: {{ reads: [todos], schema_hash: '0000' }}\n")
                    .replace("todos.list", "old")
                    .replace("/todos", "/old"),
            ),
            &store,
        )
        .unwrap();
        assert_eq!(r.endpoints()[0].schema_current, Some(true));
        assert_eq!(r.endpoints()[1].schema_current, Some(false));
    }
}
