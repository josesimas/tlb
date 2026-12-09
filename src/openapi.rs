//! The contracts as an OpenAPI document, so that the API a frontend called into existence can
//! type the frontend in turn. Rebuilt from the registry; nothing reads it back.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::contract::{Auth, ColumnType, Contract, Expect, Step};
use crate::registry::{Registry, reference};
use crate::store::{SqliteStore, StatementInfo};

pub fn document(registry: &Registry, store: &SqliteStore) -> Value {
    let mut paths: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut endpoints: Vec<_> = registry.endpoints().iter().collect();
    endpoints.sort_by(|a, b| a.contract.id.cmp(&b.contract.id));
    for endpoint in endpoints.into_iter().filter(|e| e.contract.state.served()) {
        let c = &endpoint.contract;
        let infos = store.check(&c.steps).unwrap_or_default();
        paths
            .entry(c.route.path.clone())
            .or_default()
            .insert(c.route.method.to_ascii_lowercase(), operation(c, &infos));
    }
    json!({
        "openapi": "3.1.0",
        "info": { "title": "TLB", "version": "1", "description": "Generated from the contracts in tlb/contracts." },
        "paths": paths,
        "components": {
            "securitySchemes": { "bearer": { "type": "http", "scheme": "bearer", "bearerFormat": "JWT" } },
            "schemas": { "Error": {
                "type": "object",
                "required": ["error"],
                "properties": { "error": {
                    "type": "object",
                    "required": ["code", "message"],
                    "properties": {
                        "code": { "type": "string" },
                        "message": { "type": "string" },
                        "details": {},
                        "did_you_mean": { "type": "string" }
                    }
                } }
            } }
        }
    })
}

fn operation(c: &Contract, infos: &[StatementInfo]) -> Value {
    let mut parameters = Vec::new();
    let template_names = c
        .route
        .path
        .split('/')
        .filter_map(|s| s.strip_prefix('{').and_then(|s| s.strip_suffix('}')));
    for name in template_names {
        let schema = c.input.path.as_ref().map(|p| p["properties"][name].clone());
        parameters.push(json!({
            "name": name,
            "in": "path",
            "required": true,
            "schema": schema.filter(|s| !s.is_null()).unwrap_or(json!({ "type": "string" })),
        }));
    }
    if let Some(query) = &c.input.query {
        let required: Vec<&str> = query["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for (name, schema) in query["properties"].as_object().into_iter().flatten() {
            parameters.push(json!({
                "name": name,
                "in": "query",
                "required": required.contains(&name.as_str()),
                "schema": schema,
            }));
        }
    }

    // What the client said it expects, if it said; otherwise what the steps give.
    let story = c.provenance.as_ref();
    let said = story
        .and_then(|p| p["extensions"].as_array())
        .into_iter()
        .flatten()
        .rev()
        .chain(story)
        .map(|made| &made["hints"])
        .find(|hints| hints["returns"].is_object());
    let answer = match said {
        Some(hints) => hints["returns"].clone(),
        None => schema_of(&c.output.body, &c.steps, infos),
    };
    let intent = story.and_then(|p| p["hints"]["intent"].as_str());

    let mut responses = Map::new();
    let mut ok = json!({ "description": "The answer." });
    if !c.output.body.is_null() {
        ok["content"] = json!({ "application/json": { "schema": answer } });
    }
    responses.insert(c.output.status.to_string(), ok);
    responses.insert(
        "default".into(),
        json!({
            "description": "An error.",
            "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } }
        }),
    );

    let mut operation = json!({
        "operationId": c.id,
        "x-tlb-contract": c.label(),
        "parameters": parameters,
        "responses": responses,
    });
    if let Some(intent) = intent {
        operation["summary"] = intent.into();
    }
    if let Some(body) = &c.input.body {
        operation["requestBody"] = json!({
            "required": body["required"].as_array().is_some_and(|r| !r.is_empty()),
            "content": { "application/json": { "schema": body } }
        });
    }
    match &c.auth {
        Auth::Public => operation["security"] = json!([]),
        Auth::User => operation["security"] = json!([{ "bearer": [] }]),
        Auth::Role(role) => {
            operation["security"] = json!([{ "bearer": [] }]);
            operation["x-tlb-role"] = role.as_str().into();
        }
    }
    operation
}

/// The schema of an output mapping: each `$step` is a row or rows of that step's columns.
fn schema_of(body: &Value, steps: &[Step], infos: &[StatementInfo]) -> Value {
    match body {
        Value::String(s) => {
            let Some((name, column)) = reference(s) else {
                return json!({ "type": "string" });
            };
            let Some((step, info)) = steps.iter().zip(infos).find(|(step, _)| step.name == name)
            else {
                return json!({});
            };
            if let Some(column) = column {
                return column_schema(step, info, column);
            }
            let row = json!({
                "type": "object",
                "properties": info
                    .columns
                    .iter()
                    .map(|column| (column.clone(), column_schema(step, info, column)))
                    .collect::<Map<String, Value>>(),
            });
            match step.expect {
                Expect::One => row,
                Expect::Optional => json!({ "anyOf": [row, { "type": "null" }] }),
                Expect::Many => json!({ "type": "array", "items": row }),
                Expect::None => json!({ "type": "null" }),
            }
        }
        Value::Array(items) => json!({
            "type": "array",
            "prefixItems": items.iter().map(|v| schema_of(v, steps, infos)).collect::<Vec<_>>(),
        }),
        Value::Object(map) => json!({
            "type": "object",
            "properties": map
                .iter()
                .map(|(k, v)| (k.clone(), schema_of(v, steps, infos)))
                .collect::<Map<String, Value>>(),
        }),
        Value::Null => json!({ "type": "null" }),
        Value::Bool(_) => json!({ "type": "boolean" }),
        Value::Number(_) => json!({ "type": "number" }),
    }
}

/// What is known of a column's type: how the contract presents it, else how the table
/// declares it. Whether it can be null isn't known, so nothing is said about that.
fn column_schema(step: &Step, info: &StatementInfo, column: &str) -> Value {
    match step.columns.get(column) {
        Some(ColumnType::Boolean) => return json!({ "type": "boolean" }),
        Some(ColumnType::Json) => return json!({}),
        None => {}
    }
    let declared = info.declared.get(column).map(|t| t.to_ascii_uppercase());
    let Some(t) = declared else {
        return json!({});
    };
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if has(&["BOOL"]) {
        json!({ "type": "boolean" })
    } else if has(&["INT"]) {
        json!({ "type": "integer" })
    } else if has(&["CHAR", "TEXT", "CLOB", "DATE", "TIME"]) {
        json!({ "type": "string" })
    } else if has(&["REAL", "FLOA", "DOUB", "NUM", "DEC"]) {
        json!({ "type": "number" })
    } else {
        json!({})
    }
}
