//! The example contracts in examples/todo, served through the gateway from a database laid
//! out as TUD leaves one.

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use tlb::registry::Registry;
use tlb::server::{self, App};
use tlb::store::SqliteStore;

fn app(dir: &Path, dev_auth: bool) -> Router {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/todo");
    let db = dir.join("todo.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(&std::fs::read_to_string(example.join("schema.sql")).unwrap())
        .unwrap();
    // One of TUD's own tables, as a real TUD database has.
    conn.execute_batch("CREATE TABLE _tud_meta (key TEXT PRIMARY KEY, value TEXT)")
        .unwrap();
    drop(conn);
    let store = SqliteStore::open(&db).unwrap();
    let registry = Registry::load(&example.join("tlb/contracts"), &store).unwrap();
    assert_eq!(registry.endpoints().len(), 6);
    server::router(Arc::new(App {
        registry,
        store,
        dev_auth,
    }))
}

/// Sends one request and gives the status, the contract that answered and the body.
async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    user: Option<&str>,
    body: Option<&str>,
) -> (StatusCode, Option<String>, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(user) = user {
        request = request.header("TLB-Dev-User", user);
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    let response = app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let contract = response
        .headers()
        .get("tlb-contract")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, contract, value)
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

#[tokio::test]
async fn a_todo_goes_through_its_whole_life() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), true);

    let (status, contract, todo) =
        call(&app, "POST", "/todos", Some("7"), Some(r#"{"title": "buy milk"}"#)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(contract.as_deref(), Some("todos.create@1"));
    assert_eq!(todo["id"], 1);
    assert_eq!(todo["title"], "buy milk");
    assert_eq!(todo["done"], false);
    assert!(todo["created_at"].is_string());

    call(&app, "POST", "/todos", Some("7"), Some(r#"{"title": "walk", "done": true}"#)).await;

    let (status, _, list) = call(&app, "GET", "/todos", Some("7"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["title"], "walk");

    let (_, _, open) = call(&app, "GET", "/todos?done=false", Some("7"), None).await;
    assert_eq!(open.as_array().unwrap().len(), 1);
    assert_eq!(open[0]["title"], "buy milk");
    let (_, _, first) = call(&app, "GET", "/todos?limit=1", Some("7"), None).await;
    assert_eq!(first.as_array().unwrap().len(), 1);

    let (status, contract, one) = call(&app, "GET", "/todos/1", Some("7"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(contract.as_deref(), Some("todos.get@1"));
    assert_eq!(one["title"], "buy milk");

    let (status, _, changed) =
        call(&app, "PATCH", "/todos/1", Some("7"), Some(r#"{"done": true}"#)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(changed, json!({"id": 1, "title": "buy milk", "done": true, "created_at": one["created_at"]}));

    // The fixed path wins over /todos/{id}.
    let (_, contract, summary) = call(&app, "GET", "/todos/summary", Some("7"), None).await;
    assert_eq!(contract.as_deref(), Some("todos.summary@1"));
    assert_eq!(summary, json!({"total": 2, "done": 2}));

    let (status, _, body) = call(&app, "DELETE", "/todos/1", Some("7"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);
    let (status, _, body) = call(&app, "GET", "/todos/1", Some("7"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&body), "not_found");
}

#[tokio::test]
async fn one_caller_cannot_reach_another_callers_rows() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), true);
    call(&app, "POST", "/todos", Some("7"), Some(r#"{"title": "mine"}"#)).await;

    let (_, _, list) = call(&app, "GET", "/todos", Some("8"), None).await;
    assert_eq!(list, json!([]));
    for (method, body) in [("GET", None), ("PATCH", Some(r#"{"done": true}"#)), ("DELETE", None)] {
        let (status, _, _) = call(&app, method, "/todos/1", Some("8"), body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
    }
    let (_, _, mine) = call(&app, "GET", "/todos/1", Some("7"), None).await;
    assert_eq!(mine["done"], false);

    // The caller is who the gateway says, whatever the request claims.
    let (status, _, body) = call(
        &app,
        "POST",
        "/todos",
        Some("8"),
        Some(r#"{"title": "x", "auth_user": 7}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "invalid_input");
    let (_, _, summary) = call(&app, "GET", "/todos/summary?auth_user=7", Some("8"), None).await;
    assert_eq!(code(&summary), "invalid_input");
}

/// Method, path, caller, body, and the status and code that must come back.
type Case = (
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    u16,
    &'static str,
);

#[tokio::test]
async fn refusals_say_what_was_wrong() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), true);

    let cases: [Case; 11] = [
        ("GET", "/todos", None, None, 401, "unauthenticated"),
        ("GET", "/todoss", Some("7"), None, 404, "unknown_route"),
        ("PUT", "/todos", Some("7"), None, 404, "unknown_route"),
        ("GET", "/todos/1/2", Some("7"), None, 404, "unknown_route"),
        ("POST", "/todos", Some("7"), Some("{"), 400, "bad_request"),
        ("POST", "/todos", Some("7"), None, 422, "invalid_input"),
        ("POST", "/todos", Some("7"), Some(r#"{"title": ""}"#), 422, "invalid_input"),
        ("POST", "/todos", Some("7"), Some(r#"{"title": "x", "due": "soon"}"#), 422, "invalid_input"),
        ("GET", "/todos?limit=many", Some("7"), None, 422, "invalid_input"),
        ("GET", "/todos?colour=red", Some("7"), None, 422, "invalid_input"),
        ("GET", "/todos/first", Some("7"), None, 422, "invalid_input"),
    ];
    for (method, uri, user, body, status, expected) in cases {
        let (got, _, answer) = call(&app, method, uri, user, body).await;
        assert_eq!(got.as_u16(), status, "{method} {uri}: {answer}");
        assert_eq!(code(&answer), expected, "{method} {uri}");
    }

    let (_, _, answer) = call(&app, "POST", "/todos", Some("7"), Some(r#"{"title": 5}"#)).await;
    let detail = &answer["error"]["details"][0];
    assert_eq!(detail["in"], "body");
    assert_eq!(detail["at"], "/title");

    // Text that looks like SQL is a value like any other.
    let title = "x'); DROP TABLE todos; --";
    let body = json!({ "title": title }).to_string();
    let (status, _, todo) = call(&app, "POST", "/todos", Some("7"), Some(&body)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(todo["title"], title);
}

#[tokio::test]
async fn without_dev_auth_nobody_is_signed_in() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), false);
    let (status, _, body) = call(&app, "GET", "/todos", Some("7"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(code(&body), "unauthenticated");
}
