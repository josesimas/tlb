//! The checks a plan passes before it becomes a contract. Fixed code that reads only what TLB
//! trusts (the policy, the database, the statements themselves), so that nothing a request
//! says, and nothing a model was talked into, decides the outcome. docs/DESIGN.md, section 8.2.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::contract::{AUTH_USER, Step};
use crate::executor::{self, Request};
use crate::policy::{Kind, Policy, Rule};
use crate::registry::Endpoint;
use crate::store::{SqliteStore, StatementInfo};

/// What a plan is checked against.
pub struct Subject<'a> {
    pub policy: &'a Policy,
    /// The table the route is about.
    pub entity: &'a str,
    /// What the policy says about this kind of call on it.
    pub rule: &'a Rule,
    pub steps: &'a [Step],
    /// What preparing each step said about it.
    pub infos: &'a [StatementInfo],
    /// The schema changes the compilation made.
    pub ddl: &'a [String],
    /// The request that asked for the route.
    pub sample: &'a Request,
}

/// The gates that need nothing run: values, tables, ownership and schema changes.
pub fn check(s: &Subject<'_>) -> Result<(), String> {
    no_sample_values(s)?;
    allowed_tables(s)?;
    binds_the_caller(s)?;
    only_additions(s.ddl)
}

/// A value that came with the request belongs in a parameter. Copied into the SQL it would be
/// served to every later caller, and is how an injection would look.
fn no_sample_values(s: &Subject<'_>) -> Result<(), String> {
    let mut values = Vec::new();
    if let Some(body) = &s.sample.body {
        strings(body, &mut values);
    }
    values.extend(s.sample.query.iter().map(|(_, v)| v.clone()));
    for value in values.iter().filter(|v| v.chars().count() >= 3) {
        let literal = format!("'{}'", value.replace('\'', "''"));
        if let Some(step) = s.steps.iter().find(|step| step.sql.contains(&literal)) {
            return Err(format!(
                "step {} has the request's value {literal} written into its SQL",
                step.name
            ));
        }
    }
    Ok(())
}

fn strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        Value::Object(map) => map.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// No private column, and no table the policy closes.
fn allowed_tables(s: &Subject<'_>) -> Result<(), String> {
    for (step, info) in s.steps.iter().zip(s.infos) {
        for (table, column) in info.reads.iter().chain(&info.updates) {
            if s.policy.is_private(table, column) {
                return Err(format!(
                    "step {} touches {table}.{column}, which the policy keeps private",
                    step.name
                ));
            }
        }
        // The route's own table was settled when the route was allowed; a write to it reads
        // it too, to find the row.
        for (table, _) in info.reads.iter().filter(|(t, _)| !same(t, s.entity)) {
            if s.policy.rule(table, Kind::Read).is_none() {
                return Err(format!(
                    "step {} reads {table}, which the policy doesn't allow",
                    step.name
                ));
            }
        }
        for table in info.writes.iter().filter(|t| !same(t, s.entity)) {
            if s.policy.rule(table, Kind::Write).is_none() {
                return Err(format!(
                    "step {} changes {table}, which the policy doesn't allow",
                    step.name
                ));
            }
        }
    }
    Ok(())
}

/// A plan that touches rows belonging to callers has to say which caller. This only looks for
/// the parameter; `isolated` is what checks that it is used properly.
fn binds_the_caller(s: &Subject<'_>) -> Result<(), String> {
    let owned = owned_tables(s.policy, s.entity, s.rule, s.infos);
    let binds = s
        .infos
        .iter()
        .any(|info| info.params.iter().any(|p| p == AUTH_USER));
    match owned.first() {
        Some((table, _)) if !binds => Err(format!(
            "the rows of {table} belong to callers, and no step binds :{AUTH_USER}"
        )),
        _ => Ok(()),
    }
}

/// The tables the plan touches whose rows belong to callers for the way it touches them, each
/// with the column that says whose.
pub fn owned_tables(
    policy: &Policy,
    entity: &str,
    rule: &Rule,
    infos: &[StatementInfo],
) -> Vec<(String, String)> {
    let mut owned: BTreeMap<String, String> = BTreeMap::new();
    let mut add = |table: &str, kind: Kind| {
        let column = if same(table, entity) {
            rule.scoped_by.clone()
        } else {
            policy.rule(table, kind).and_then(|r| r.scoped_by)
        };
        if let Some(column) = column {
            owned.insert(table.to_string(), column);
        }
    };
    for info in infos {
        for (table, _) in &info.reads {
            add(table, Kind::Read);
        }
        for table in &info.writes {
            add(table, Kind::Write);
        }
    }
    owned.into_iter().collect()
}

/// A compilation may add to the schema and nothing else: a table, an index, a column.
fn only_additions(ddl: &[String]) -> Result<(), String> {
    for statement in ddl.iter().flat_map(|text| statements(text)) {
        let words: Vec<String> = statement
            .split_whitespace()
            .take(8)
            .map(str::to_ascii_uppercase)
            .collect();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let addition = matches!(
            words.as_slice(),
            ["CREATE", "TABLE", ..]
                | ["CREATE", "INDEX", ..]
                | ["CREATE", "UNIQUE", "INDEX", ..]
                | ["ALTER", "TABLE", _, "ADD", ..]
        );
        if !addition {
            return Err(format!(
                "the schema was changed by something other than an addition: {}",
                statement.chars().take(80).collect::<String>()
            ));
        }
    }
    Ok(())
}

/// The statements in a piece of SQL. A semicolon inside quotes doesn't end one.
fn statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for c in sql.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
                current.push(c);
            }
            None if c == ';' => out.push(std::mem::take(&mut current)),
            None => {
                if matches!(c, '\'' | '"' | '`') {
                    quote = Some(c);
                }
                current.push(c);
            }
        }
    }
    out.push(current);
    out.into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn same(table: &str, entity: &str) -> bool {
    table.eq_ignore_ascii_case(entity)
}

/// The gate that runs the plan: a caller who owns nothing sends the same request, and must
/// neither change what others own nor get an answer that depends on it. Nothing is kept.
/// A route whose rows don't belong to callers has nothing to check.
pub fn isolated(
    store: &SqliteStore,
    policy: &Policy,
    endpoint: &Endpoint,
    request: &Request,
) -> Result<(), String> {
    let contract = &endpoint.contract;
    let Some(entity) = endpoint.template.entity() else {
        return Ok(());
    };
    let kind = Kind::of(&contract.route.method, endpoint.template.params().next().is_some());
    let Some(rule) = policy.rule(&entity, kind) else {
        return Err("the policy doesn't allow this route".into());
    };
    let infos = store.check(&contract.steps).map_err(|e| e.to_string())?;
    let owned = owned_tables(policy, &entity, &rule, &infos);
    if owned.is_empty() {
        return Ok(());
    }
    // Someone who can't own anything yet.
    let id = format!("tlb-stranger-{:x}", std::process::id() as u64 ^ nanos());
    let stranger = Request {
        user: Some(Value::from(id.clone())),
        ..request.clone()
    };
    let path_values = endpoint
        .template
        .matches(&request.path)
        .ok_or("the request doesn't fit the route's own path")?;
    let params = executor::params(endpoint, &stranger, path_values)
        .map_err(|e| format!(
            "the plan doesn't take the request it was made for: {}",
            e.details.as_ref().and_then(|d| d[0]["message"].as_str()).unwrap_or(&e.message)
        ))?;
    store.stranger_test(&contract.steps, &params, &owned, &Value::from(id))
}

/// The request a contract was made for, kept beside it so the contract can be checked again
/// later: after its tables change, or before a release.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedTest {
    /// The id of the contract it tests.
    pub contract: String,
    pub request: SavedRequest,
    /// Who sent it.
    pub user: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedRequest {
    pub method: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
}

impl SavedTest {
    pub fn of(contract: &str, request: &Request) -> SavedTest {
        SavedTest {
            contract: contract.to_string(),
            request: SavedRequest {
                method: request.method.clone(),
                path: request.path.clone(),
                query: request.query.iter().cloned().collect(),
                body: request.body.clone(),
            },
            user: request.user.clone().unwrap_or(Value::Null),
            role: request.role.clone(),
        }
    }

    fn request(&self) -> Request {
        Request {
            method: self.request.method.clone(),
            path: self.request.path.clone(),
            query: self.request.query.clone().into_iter().collect(),
            body: self.request.body.clone(),
            user: Some(self.user.clone()).filter(|u| !u.is_null()),
            role: self.role.clone(),
        }
    }

    /// Runs the test and keeps nothing: the request still reaches its contract, the contract
    /// still runs for the caller it was made for, and a caller who owns nothing still can't
    /// reach what others own. A row the request named may be gone by now, which is fine.
    pub fn run(
        &self,
        registry: &crate::registry::Registry,
        store: &SqliteStore,
        policy: &Policy,
    ) -> Result<(), String> {
        let request = self.request();
        let (endpoint, _) = registry
            .find(&request.method, &request.path)
            .ok_or("no contract answers its request any more")?;
        if endpoint.contract.id != self.contract {
            return Err(format!("its request is now answered by {}", endpoint.contract.id));
        }
        self.run_on(endpoint, store, policy)
    }

    /// The same, against a contract that may not be registered yet.
    pub fn run_on(
        &self,
        endpoint: &Endpoint,
        store: &SqliteStore,
        policy: &Policy,
    ) -> Result<(), String> {
        let request = self.request();
        let path_values = endpoint
            .template
            .matches(&request.path)
            .ok_or("its request doesn't fit the contract's path any more")?;
        let params = executor::params(endpoint, &request, path_values)
            .map_err(|e| format!("the contract refuses its request: {}", e.message))?;
        match store.dry_run(&endpoint.contract.steps, &params) {
            Ok(_)
            | Err(crate::store::StoreError::NotFound { .. })
            | Err(crate::store::StoreError::Refused { .. })
            | Err(crate::store::StoreError::Constraint(_)) => {}
            Err(e) => return Err(format!("it fails when run: {e}")),
        }
        isolated(store, policy, endpoint, &request)
    }
}

/// The saved tests of one contract: the request it was made for and one for each extension.
pub fn tests_of(dir: &std::path::Path, contract: &str) -> Vec<SavedTest> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("{contract}.")) && n.ends_with(".test.yaml"))
        })
        .collect();
    files.sort();
    files
        .iter()
        .filter_map(|file| std::fs::read_to_string(file).ok())
        .filter_map(|text| serde_yaml_ng::from_str::<SavedTest>(&text).ok())
        .filter(|test| test.contract == contract)
        .collect()
}

/// Gate 6: a contract may grow, and nothing its callers rely on may change. `old` and `new`
/// are the same contract before and after; `tests` are the requests the old one was made for.
pub fn compatible(
    old: &Endpoint,
    new: &Endpoint,
    tests: &[SavedTest],
    store: &SqliteStore,
    policy: &Policy,
) -> Result<(), String> {
    for (what, was, is) in [
        ("path", &old.contract.input.path, &new.contract.input.path),
        ("query", &old.contract.input.query, &new.contract.input.query),
        ("body", &old.contract.input.body, &new.contract.input.body),
    ] {
        let empty = Value::Null;
        let (was, is) = (was.as_ref().unwrap_or(&empty), is.as_ref().unwrap_or(&empty));
        for (name, schema) in was["properties"].as_object().into_iter().flatten() {
            let now = &is["properties"][name];
            if now.is_null() {
                return Err(format!("it no longer takes {name} in the {what}"));
            }
            if now["type"] != schema["type"] {
                return Err(format!("{name} in the {what} changed type"));
            }
        }
        let required = |schema: &Value| -> Vec<String> {
            schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        };
        let before = required(was);
        if let Some(name) = required(is).into_iter().find(|n| !before.contains(n)) {
            return Err(format!("{name} in the {what} became required"));
        }
    }

    if old.contract.output.status != new.contract.output.status {
        return Err("it answers with another status".into());
    }
    // Every column a caller could have read is still given, by a step of the same name.
    let columns = |endpoint: &Endpoint| -> Result<BTreeMap<String, Vec<String>>, String> {
        let infos = store.check(&endpoint.contract.steps).map_err(|e| e.to_string())?;
        Ok(endpoint
            .contract
            .steps
            .iter()
            .zip(infos)
            .map(|(step, info)| (step.name.clone(), info.columns))
            .collect())
    };
    let (before, after) = (columns(old)?, columns(new)?);
    let mut used = Vec::new();
    references(&old.contract.output.body, &mut used);
    let mut still = Vec::new();
    references(&new.contract.output.body, &mut still);
    for reference in &used {
        if !still.contains(reference) {
            return Err(format!("its answer no longer holds ${}", reference.0));
        }
        let now = after.get(&reference.0).cloned().unwrap_or_default();
        for column in before.get(&reference.0).into_iter().flatten() {
            if reference.1.as_ref().is_none_or(|c| c == column) && !now.contains(column) {
                return Err(format!("its answer lost the field {column}"));
            }
        }
    }

    for test in tests {
        test.run_on(new, store, policy).map_err(|why| {
            format!(
                "the request {} {} it was made for no longer works: {why}",
                test.request.method, test.request.path
            )
        })?;
    }
    Ok(())
}

/// Every `$step` and `$step.column` in an output mapping.
fn references(body: &Value, out: &mut Vec<(String, Option<String>)>) {
    match body {
        Value::String(s) => {
            if let Some((step, column)) = crate::registry::reference(s) {
                out.push((step.to_string(), column.map(String::from)));
            }
        }
        Value::Array(items) => items.iter().for_each(|v| references(v, out)),
        Value::Object(map) => map.values().for_each(|v| references(v, out)),
        _ => {}
    }
}

fn nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_statements() {
        assert_eq!(
            statements("CREATE TABLE a (x TEXT DEFAULT 'a;b');\nCREATE INDEX i ON a(x); "),
            ["CREATE TABLE a (x TEXT DEFAULT 'a;b')", "CREATE INDEX i ON a(x)"]
        );
        assert!(statements(" ; ").is_empty());
    }

    #[test]
    fn only_additions_pass() {
        let ok = |sql: &str| only_additions(&[sql.to_string()]);
        assert!(ok("CREATE TABLE todos (id INTEGER PRIMARY KEY); create index i on todos(id)").is_ok());
        assert!(ok("ALTER TABLE todos ADD COLUMN due TEXT").is_ok());
        assert!(ok("alter table todos add due text").is_ok());
        assert!(ok("CREATE UNIQUE INDEX u ON todos(title)").is_ok());
        for bad in [
            "DROP TABLE todos",
            "ALTER TABLE todos DROP COLUMN title",
            "ALTER TABLE todos RENAME TO old",
            "CREATE TABLE a (id INTEGER PRIMARY KEY); DROP TABLE b",
            "CREATE VIEW v AS SELECT * FROM todos",
            "CREATE TRIGGER t AFTER INSERT ON todos BEGIN SELECT 1; END",
            "DROP INDEX i",
        ] {
            assert!(ok(bad).is_err(), "{bad}");
        }
    }
}
