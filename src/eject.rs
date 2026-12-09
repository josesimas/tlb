//! The exit: the contracts written out as an ordinary Axum project, one handler per contract
//! with its SQL in plain sight and the schema as a migration. Nothing in the result knows
//! about TLB, TUD or a model. docs/DESIGN.md, section 11.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::contract::{Auth, ColumnType, Contract, Expect, Run};
use crate::policy::{Kind, Policy};
use crate::registry::{Registry, reference};

/// What the handlers lean on, written out as it is.
const RUNTIME: &str = include_str!("../eject/runtime.rs");

/// The support code is compiled with TLB's own tests, so that what is written out builds.
#[cfg(test)]
#[path = "../eject/runtime.rs"]
mod runtime;

/// What was written, and what a person has to finish.
#[derive(Debug, Default)]
pub struct Ejected {
    pub handlers: usize,
    /// Contracts that couldn't be carried over as they are, each with why.
    pub notes: Vec<String>,
}

/// Writes the project to `out`, which must be empty or not exist.
pub fn eject(
    out: &Path,
    name: &str,
    registry: &Registry,
    policy: &Policy,
    schema: &[String],
) -> Result<Ejected> {
    if out.exists() && std::fs::read_dir(out)?.next().is_some() {
        bail!("{} isn't empty", out.display());
    }
    let mut ejected = Ejected::default();
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    // module, method, path
    let mut routes: Vec<(String, String, String)> = Vec::new();

    let mut endpoints: Vec<_> = registry.endpoints().iter().collect();
    endpoints.sort_by(|a, b| a.contract.id.cmp(&b.contract.id));
    for endpoint in endpoints {
        let c = &endpoint.contract;
        if !c.state.served() {
            ejected.notes.push(format!("{} is left out: it isn't served ({:?})", c.id, c.state));
            continue;
        }
        if method_fn(&c.route.method).is_none() {
            ejected.notes.push(format!("{} is left out: no route for the method {}", c.id, c.route.method));
            continue;
        }
        // The policy is applied once, here: what it says today is written into the handler.
        let kind = Kind::of(&c.route.method, endpoint.template.params().next().is_some());
        let rule = endpoint.template.entity().and_then(|entity| policy.rule(&entity, kind));
        let auth = match (policy.route_denied(&c.route.path), rule) {
            (true, _) | (false, None) => {
                ejected.notes.push(format!("{} is left out: the policy doesn't allow it", c.id));
                continue;
            }
            (false, Some(rule)) => stricter(&c.auth, &rule.auth),
        };
        let module = module_name(&c.id);
        let scripted = c.steps.iter().any(|s| s.script.is_some());
        if scripted {
            ejected.notes.push(format!(
                "{} has a script: src/handlers/{module}.rs holds it as a comment and answers 501 until it is written in Rust",
                c.id
            ));
        }
        files.insert(format!("src/handlers/{module}.rs"), handler(c, &auth, scripted));
        routes.push((module, c.route.method.clone(), c.route.path.clone()));
        ejected.handlers += 1;
    }

    let modules: String = routes.iter().map(|(module, _, _)| format!("pub mod {module};\n")).collect();
    files.insert("src/handlers/mod.rs".into(), format!("//! One module per endpoint.\n\n{modules}"));
    files.insert("src/runtime.rs".into(), RUNTIME.to_string());
    files.insert("src/main.rs".into(), main_rs(&routes));
    files.insert("Cargo.toml".into(), cargo_toml(name));
    files.insert(".gitignore".into(), "/target\n*.sqlite\n*.sqlite-shm\n*.sqlite-wal\n".into());
    let mut migration = String::from("-- The tables as they were when the project was ejected.\n\n");
    for statement in schema {
        migration.push_str(statement.trim().trim_end_matches(';'));
        migration.push_str(";\n\n");
    }
    files.insert("migrations/0001_schema.sql".into(), migration);
    files.insert("README.md".into(), readme(name, &routes, &ejected.notes));

    for (file, text) in files {
        let path = out.join(&file);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, text).with_context(|| format!("can't write {}", path.display()))?;
    }
    Ok(ejected)
}

/// Whoever both let in: the narrower of what the contract says and what the policy says.
fn stricter(contract: &Auth, policy: &Auth) -> Auth {
    match (contract, policy) {
        (Auth::Role(_), _) => contract.clone(),
        (_, Auth::Role(_)) => policy.clone(),
        (Auth::User, _) | (_, Auth::User) => Auth::User,
        _ => Auth::Public,
    }
}

fn method_fn(method: &str) -> Option<&'static str> {
    Some(match method {
        "GET" => "get",
        "POST" => "post",
        "PUT" => "put",
        "PATCH" => "patch",
        "DELETE" => "delete",
        _ => return None,
    })
}

/// `todos.create` as a module: `todos_create`.
fn module_name(id: &str) -> String {
    let name: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect();
    if name.starts_with(|c: char| c.is_ascii_digit()) { format!("c_{name}") } else { name }
}

/// Text as a Rust raw string, with as many `#` as it takes.
fn raw(text: &str) -> String {
    let mut hashes = String::from("#");
    while text.contains(&format!("\"{hashes}")) {
        hashes.push('#');
    }
    format!("r{hashes}\"{text}\"{hashes}")
}

fn schema_arg(schema: &Option<Value>) -> String {
    match schema {
        Some(schema) => {
            let text = serde_json::to_string_pretty(schema).unwrap_or_default();
            format!("Some({})", raw(&text).replace('\n', "\n    "))
        }
        None => "None".into(),
    }
}

fn handler(c: &Contract, auth: &Auth, scripted: bool) -> String {
    let mut out = format!(
        "//! `{} {}`, ejected from the contract {}.\n",
        c.route.method,
        c.route.path,
        c.label()
    );
    if let Some(intent) = c.provenance.as_ref().and_then(|p| p["hints"]["intent"].as_str()) {
        out.push_str(&format!("//!\n//! {}\n", intent.replace('\n', " ")));
    }
    out.push('\n');
    let mut uses = vec!["App", "Call", "Failure", "Input", "Reply"];
    if !scripted && c.steps.iter().any(|s| s.run == Run::Turn && !s.columns.is_empty()) {
        uses.insert(4, "Kind");
    }
    if !scripted && expression(&c.output.body).contains("json!(") {
        out.push_str("use serde_json::json;

");
    }
    out.push_str(&format!("use crate::runtime::{{{}}};
", uses.join(", ")));
    out.push_str(&format!("\npub const PATH: &str = {:?};\n\n", c.route.path));
    out.push_str(&format!(
        "/// What the endpoint takes: JSON Schemas for the path, the query and the body.\nstatic INPUT: Input = Input::new(\n    {},\n    {},\n    {},\n);\n\n",
        schema_arg(&c.input.path),
        schema_arg(&c.input.query),
        schema_arg(&c.input.body)
    ));
    for step in c.steps.iter().filter(|s| s.script.is_none()) {
        out.push_str(&format!("const {}: &str = {};\n\n", constant(&step.name), raw(step.sql.trim())));
    }

    let caller = match auth {
        Auth::Public => String::new(),
        Auth::User => "    let caller = call.caller()?;\n".into(),
        Auth::Role(role) => format!("    let caller = call.role({role:?})?;\n"),
    };
    if scripted {
        out.push_str("// The contract decided what to do in a script, which isn't carried over. This is it:\n//\n");
        for step in c.steps.iter().filter(|s| s.script.is_some()) {
            for line in step.script.as_deref().unwrap_or_default().lines() {
                out.push_str(&format!("//     {line}\n"));
            }
        }
        out.push_str(&format!(
            "//\n// `db.run(\"name\", values)` ran the statement of that name above. In Rust that is\n// `app.write(|tx| {{ p.set(\"id\", ...); tx.one(\"name\", NAME, &mut p, &[]) }})`.\n\npub fn handle(_app: &App, call: &Call) -> Result<Reply, Failure> {{\n{}    let _p = INPUT.check(call)?;\n    let _ = ({});\n    Err(Failure::new(501, \"not_ejected\", \"This endpoint's logic was a script and has to be written.\"))\n}}\n",
            caller.replace("let caller", "let _caller"),
            c.steps
                .iter()
                .filter(|s| s.script.is_none())
                .map(|s| constant(&s.name))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        return out;
    }

    let mut used = BTreeSet::new();
    collect(&c.output.body, &mut used);
    let writes = c.route.method != "GET";
    out.push_str("pub fn handle(app: &App, call: &Call) -> Result<Reply, Failure> {\n");
    out.push_str(&caller);
    out.push_str("    let mut p = INPUT.check(call)?;\n");
    if *auth != Auth::Public {
        out.push_str("    p.caller(caller);\n");
    }
    out.push_str(&format!("    app.{}(|tx| {{\n", if writes { "write" } else { "read" }));
    for step in c.steps.iter().filter(|s| s.run == Run::Turn) {
        let name = constant(&step.name);
        let kinds: Vec<String> = step
            .columns
            .iter()
            .map(|(column, kind)| {
                let kind = match kind {
                    ColumnType::Boolean => "Kind::Boolean",
                    ColumnType::Json => "Kind::Json",
                };
                format!("({column:?}, {kind})")
            })
            .collect();
        let kinds = format!("&[{}]", kinds.join(", "));
        let call = match step.expect {
            Expect::One => format!("tx.one({:?}, {name}, &mut p, {kinds})?", step.name),
            Expect::Optional => format!("tx.optional({:?}, {name}, &mut p, {kinds})?", step.name),
            Expect::Many => format!("tx.many({name}, &p, {kinds})?"),
            Expect::None => format!("tx.none({name}, &p)?"),
        };
        if used.contains(&step.name) {
            out.push_str(&format!("        let {} = {call};\n", variable(&step.name)));
        } else {
            out.push_str(&format!("        {call};\n"));
        }
    }
    out.push_str(&format!(
        "        Ok(Reply::new({}, {}))\n    }})\n}}\n",
        c.output.status,
        expression(&c.output.body)
    ));
    // A handler that binds no caller and has no single-row step never changes `p`.
    let changes = *auth != Auth::Public
        || c.steps.iter().any(|s| s.run == Run::Turn && matches!(s.expect, Expect::One | Expect::Optional));
    if !changes {
        out = out.replace("    let mut p = INPUT.check(call)?;
", "    let p = INPUT.check(call)?;
");
    }
    out
}

fn constant(step: &str) -> String {
    step.to_ascii_uppercase()
}

fn variable(step: &str) -> String {
    format!("s_{}", step.to_ascii_lowercase())
}

fn collect(body: &Value, used: &mut BTreeSet<String>) {
    match body {
        Value::String(s) => {
            if let Some((step, _)) = reference(s) {
                used.insert(step.to_string());
            }
        }
        Value::Array(items) => items.iter().for_each(|v| collect(v, used)),
        Value::Object(map) => map.values().for_each(|v| collect(v, used)),
        _ => {}
    }
}

/// The output mapping as a Rust expression that builds the JSON.
fn expression(body: &Value) -> String {
    match body {
        // A step's whole result isn't needed again, so it is handed over as it is.
        Value::String(s) if matches!(reference(s), Some((_, None))) => {
            variable(reference(s).map_or("", |(step, _)| step))
        }
        Value::String(s) if reference(s).is_some() => inside(body),
        other => format!("json!({})", inside(other)),
    }
}

/// The same, as it is written inside `json!`.
fn inside(body: &Value) -> String {
    match body {
        Value::String(s) => match reference(s) {
            Some((step, None)) => format!("{}.clone()", variable(step)),
            Some((step, Some(column))) => format!("{}[{column:?}].clone()", variable(step)),
            None => format!("{:?}", s.strip_prefix('$').unwrap_or(s)),
        },
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(inside).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let fields: Vec<String> = map.iter().map(|(k, v)| format!("{k:?}: {}", inside(v))).collect();
            format!("{{ {} }}", fields.join(", "))
        }
        other => other.to_string(),
    }
}

fn main_rs(routes: &[(String, String, String)]) -> String {
    let mut by_path: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for (module, method, path) in routes {
        by_path.entry(path).or_default().push((module, method));
    }
    let mut router = String::new();
    for (path, handlers) in &by_path {
        let chain: Vec<String> = handlers
            .iter()
            .enumerate()
            .map(|(i, (module, method))| {
                let f = method_fn(method).unwrap_or("get");
                let call = format!(
                    "{f}(|State(app): State<Arc<App>>, request: Request| serve(app, request, handlers::{module}::PATH, handlers::{module}::handle))"
                );
                if i == 0 { call } else { format!(".{call}") }
            })
            .collect();
        router.push_str(&format!("        .route(\n            {path:?},\n            {},\n        )\n", chain.join("\n                ")));
    }
    // Only the first handler of a path is named by a function; the rest are chained onto it.
    let mut methods: Vec<&str> = by_path
        .values()
        .filter_map(|handlers| method_fn(handlers[0].1))
        .collect();
    methods.sort();
    methods.dedup();
    format!(
        r#"//! The server: one route per endpoint, each answered by its handler in `handlers`.

mod handlers;
mod runtime;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::{{Request, State}};
use axum::routing::{{{methods}}};

use runtime::{{App, serve, unknown}};

fn router(app: Arc<App>) -> Router {{
    Router::new()
{router}        .fallback(unknown)
        .with_state(app)
}}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {{
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let database = PathBuf::from(var("DATABASE").unwrap_or_else(|| "app.sqlite".into()));
    let address = format!(
        "{{}}:{{}}",
        var("HOST").unwrap_or_else(|| "127.0.0.1".into()),
        var("PORT").unwrap_or_else(|| "8080".into())
    );
    // TOKEN_SECRET: the secret callers' tokens are signed with (JWT, HS256).
    // DEV_AUTH=1: trust the X-Dev-User header instead. Only for a machine nobody else can reach.
    let app = App::open(
        &database,
        include_str!("../migrations/0001_schema.sql"),
        var("TOKEN_SECRET"),
        var("DEV_AUTH").is_some_and(|v| v == "1"),
    )?;
    let listener = tokio::net::TcpListener::bind(&address).await?;
    eprintln!("serving {{}} at http://{{}}", database.display(), listener.local_addr()?);
    axum::serve(listener, router(Arc::new(app)))
        .with_graceful_shutdown(async {{
            let _ = tokio::signal::ctrl_c().await;
        }})
        .await?;
    Ok(())
}}
"#,
        methods = methods.join(", "),
    )
}

fn cargo_toml(name: &str) -> String {
    format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2024"

[dependencies]
axum = "0.8"
base64 = "0.23"
hmac = "0.13"
jsonschema = {{ version = "0.64", default-features = false }}
rusqlite = {{ version = "0.43", features = ["bundled"] }}
serde_json = "1"
sha2 = "0.11"
tokio = {{ version = "1", features = ["macros", "rt-multi-thread", "net", "signal"] }}
"#
    )
}

fn readme(name: &str, routes: &[(String, String, String)], notes: &[String]) -> String {
    let mut text = format!(
        "# {name}\n\nAn Axum server with a SQLite database. It was ejected from a TLB project and doesn't need\nTLB, TUD or a model: every endpoint is a handler in `src/handlers`, with its SQL and the\nJSON Schema of its input in plain sight, and `migrations/0001_schema.sql` creates the tables\nin a database that has none.\n\n```console\n$ DATABASE=app.sqlite TOKEN_SECRET=<32 characters or more> cargo run\n```\n\n`DATABASE` (default `app.sqlite`), `HOST` (`127.0.0.1`) and `PORT` (`8080`) say what to serve\nand where. Callers send `Authorization: Bearer <token>`, a JWT signed with `TOKEN_SECRET`\n(HS256) whose `sub` is who they are and `role` their role. `DEV_AUTH=1` trusts the\n`X-Dev-User` and `X-Dev-Role` headers instead, which is only fit for your own machine.\n\nWho may call each endpoint was decided by the policy when the project was ejected and is now\nthe first line of each handler.\n\n## Endpoints\n\n| | | Handler |\n|---|---|---|\n"
    );
    for (module, method, path) in routes {
        text.push_str(&format!("| `{method}` | `{path}` | `src/handlers/{module}.rs` |\n"));
    }
    if !notes.is_empty() {
        text.push_str("\n## To finish by hand\n\n");
        for note in notes {
            text.push_str(&format!("- {note}\n"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn writes_output_mappings_as_rust() {
        assert_eq!(expression(&json!("$row")), "s_row");
        assert_eq!(expression(&json!("$row.id")), "s_row[\"id\"].clone()");
        assert_eq!(expression(&Value::Null), "json!(null)");
        assert_eq!(
            expression(&json!({"items": "$rows", "total": "$count.n", "kind": "list", "page": [1, "$row", {"a": "$row.id"}]})),
            "json!({ \"items\": s_rows.clone(), \"kind\": \"list\", \"page\": [1, s_row.clone(), { \"a\": s_row[\"id\"].clone() }], \"total\": s_count[\"n\"].clone() })"
        );
        assert_eq!(expression(&json!("$$5")), "json!(\"$5\")");
        assert_eq!(expression(&json!(["$row"])), "json!([s_row.clone()])");
    }

    #[test]
    fn quotes_text_whatever_it_holds() {
        assert_eq!(raw("SELECT 1"), "r#\"SELECT 1\"#");
        assert_eq!(raw("say \"#hi\"#"), "r##\"say \"#hi\"#\"##");
        assert_eq!(module_name("todos.create"), "todos_create");
        assert_eq!(module_name("2fa.check-code"), "c_2fa_check_code");
    }

    #[test]
    fn takes_the_narrower_of_contract_and_policy() {
        let admin = Auth::Role("admin".into());
        assert_eq!(stricter(&Auth::Public, &Auth::Public), Auth::Public);
        assert_eq!(stricter(&Auth::Public, &Auth::User), Auth::User);
        assert_eq!(stricter(&Auth::User, &Auth::Public), Auth::User);
        assert_eq!(stricter(&Auth::User, &admin), admin);
        assert_eq!(stricter(&admin, &Auth::Public), admin);
    }
}
