//! Explore mode with a compiler that answers from a script instead of asking a model: it
//! changes the schema as TUD would and hands back the plans it was given.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use tlb::compiler::{CompileError, Compiler, Prepared, parse};
use tlb::executor::Request;
use tlb::explore::{Explore, Hints};
use tlb::registry::Registry;
use tlb::server::{self, App};
use tlb::store::SqliteStore;

const TODOS: &str = "CREATE TABLE todos (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    title TEXT NOT NULL,
    done INTEGER NOT NULL DEFAULT 0,
    owner_id INTEGER NOT NULL)";

/// What the script's compiler saw and did, for the tests to look at.
#[derive(Default)]
struct Seen {
    briefs: Mutex<Vec<Value>>,
    undone: Mutex<Vec<i64>>,
}

/// Tells a test that a compilation has started, then waits to be let go.
type Pause = (Mutex<Sender<()>>, Mutex<Receiver<()>>);

struct Scripted {
    db: PathBuf,
    answers: Mutex<VecDeque<Value>>,
    seen: Arc<Seen>,
    pause: Option<Pause>,
}

impl Compiler for Scripted {
    fn prepare(&self, brief: &Value) -> Result<Prepared, CompileError> {
        self.seen.briefs.lock().unwrap().push(brief.clone());
        if let Some((started, go_on)) = &self.pause {
            started.lock().unwrap().send(()).unwrap();
            go_on.lock().unwrap().recv().unwrap();
        }
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| CompileError::Failed("the script has no more answers".into()))?;
        // Like TUD, change the schema before answering.
        let conn = rusqlite::Connection::open(&self.db).unwrap();
        for ddl in answer["ddl"].as_array().into_iter().flatten() {
            conn.execute_batch(ddl.as_str().unwrap()).unwrap();
        }
        parse(answer)
    }

    fn undo(&self, op_id: i64) -> Result<(), CompileError> {
        self.seen.undone.lock().unwrap().push(op_id);
        let conn = rusqlite::Connection::open(&self.db).unwrap();
        conn.execute_batch("DROP TABLE IF EXISTS todos").unwrap();
        Ok(())
    }
}

/// The plan TUD's own documentation gives for `POST /todos`.
fn create_plan() -> Value {
    json!({
        "outcome": "plan",
        "steps": [{ "name": "row", "expect": "one",
            "sql": "INSERT INTO todos (title, done, owner_id) VALUES (:title, coalesce(:done, 0), :auth_user) RETURNING id, title, done" }],
        "input": { "body": { "type": "object", "required": ["title"], "additionalProperties": false,
            "properties": { "title": { "type": "string" }, "done": { "type": "boolean" } } } },
        "output": { "status": 201, "body": "$row" },
        "tables": { "reads": [], "writes": ["todos"] },
        "op_id": 14,
        "ddl": [TODOS]
    })
}

fn list_plan() -> Value {
    json!({
        "outcome": "plan",
        "steps": [{ "name": "rows", "expect": "many",
            "sql": "SELECT id, title, done FROM todos WHERE owner_id = :auth_user ORDER BY id" }],
        "input": {},
        "output": { "status": 200, "body": "$rows" },
        "tables": { "reads": ["todos"], "writes": [] },
        "op_id": 15,
        "ddl": []
    })
}

struct World {
    app: Arc<App>,
    seen: Arc<Seen>,
    contracts: PathBuf,
    db: PathBuf,
}

/// An empty TUD-like database and an exploring TLB whose compiler gives `answers` in order.
fn world(dir: &Path, answers: Vec<Value>, pause: Option<(Sender<()>, Receiver<()>)>) -> World {
    let db = dir.join("app.sqlite");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE _tud_meta (key TEXT PRIMARY KEY, value TEXT)")
        .unwrap();
    let contracts = dir.join("tlb").join("contracts");
    std::fs::create_dir_all(&contracts).unwrap();
    let store = SqliteStore::open(&db).unwrap();
    let registry = Registry::load(&contracts, &store).unwrap();
    let seen = Arc::new(Seen::default());
    let compiler = Scripted {
        db: db.clone(),
        answers: Mutex::new(answers.into()),
        seen: seen.clone(),
        pause: pause.map(|(s, r)| (Mutex::new(s), Mutex::new(r))),
    };
    let explore = Explore::new(Box::new(compiler), contracts.clone(), dir.join("tlb/app.md"));
    World {
        app: Arc::new(App::new(registry, store, true, Some(explore))),
        seen,
        contracts,
        db,
    }
}

fn request(method: &str, path: &str, user: Option<i64>, body: Option<Value>) -> Request {
    Request {
        method: method.into(),
        path: path.into(),
        query: Vec::new(),
        body,
        user: user.map(Value::from),
    }
}

#[test]
fn a_miss_becomes_a_contract() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path(), vec![create_plan(), list_plan()], None);
    let hints = Hints {
        intent: Some("add a todo".into()),
        returns: None,
    };

    let post = request("POST", "/todos", Some(7), Some(json!({"title": "buy milk"})));
    let (reply, compiled) = w.app.serve(&post, &hints).unwrap();
    assert!(compiled);
    assert_eq!(reply.status, 201);
    assert_eq!(reply.contract, "todos.create@1");
    // `done` is a boolean of the input, so the column is answered as one.
    assert_eq!(reply.body, json!({"id": 1, "title": "buy milk", "done": false}));

    // What the compiler was told.
    let brief = w.seen.briefs.lock().unwrap()[0].clone();
    assert_eq!(brief["route"], json!({"method": "POST", "path": "/todos"}));
    assert_eq!(brief["sample"]["body"], json!({"title": "buy milk"}));
    assert_eq!(brief["params"], json!(["title", "auth_user"]));
    assert_eq!(brief["policy"], json!({"entity": "todos", "owner_column": "owner_id"}));
    assert_eq!(brief["hints"]["intent"], "add a todo");
    assert_eq!(brief["related"], json!([]));
    assert!(brief["rules"].as_str().unwrap().contains("BOOLEAN"));

    // The second call is served from the contract; the compiler isn't asked.
    let (reply, compiled) = w.app.serve(&post, &hints).unwrap();
    assert!(!compiled);
    assert_eq!(reply.body["id"], 2);
    assert_eq!(w.seen.briefs.lock().unwrap().len(), 1);

    // A second route on the same thing is told about the first, and about the rules.
    std::fs::write(dir.path().join("tlb/app.md"), "Todos are never shared.").unwrap();
    let (reply, compiled) = w
        .app
        .serve(&request("GET", "/todos", Some(7), None), &Hints::default())
        .unwrap();
    assert!(compiled);
    assert_eq!(reply.contract, "todos.list@1");
    assert_eq!(reply.body.as_array().unwrap().len(), 2);
    assert_eq!(reply.body[0]["done"], false);
    let brief = w.seen.briefs.lock().unwrap()[1].clone();
    assert_eq!(brief["related"][0]["route"]["path"], "/todos");
    let rules = brief["rules"].as_str().unwrap();
    assert!(rules.contains("BOOLEAN") && rules.ends_with("Todos are never shared."), "{rules}");
    // Another caller gets the contract, not the rows.
    let (reply, compiled) = w
        .app
        .serve(&request("GET", "/todos", Some(8), None), &Hints::default())
        .unwrap();
    assert!(!compiled);
    assert_eq!(reply.body, json!([]));

    // The contracts are files, and a frozen TLB started from them serves the same routes.
    let text = std::fs::read_to_string(w.contracts.join("todos.create.yaml")).unwrap();
    assert!(text.contains("tud_op: 14"), "{text}");
    assert!(text.contains("schema_hash"), "{text}");
    let store = SqliteStore::open(&w.db).unwrap();
    let registry = Registry::load(&w.contracts, &store).unwrap();
    assert_eq!(registry.endpoints().len(), 2);
    assert!(registry.endpoints().iter().all(|e| e.schema_current == Some(true)));
    let frozen = App::new(registry, store, true, None);
    let (reply, _) = frozen
        .serve(&request("GET", "/todos", Some(7), None), &Hints::default())
        .unwrap();
    assert_eq!(reply.body.as_array().unwrap().len(), 2);
    let missing = frozen.serve(&request("GET", "/notes", Some(7), None), &Hints::default());
    assert_eq!(missing.unwrap_err().code, "unknown_route");
}

#[test]
fn a_plan_that_does_not_hold_up_is_undone() {
    let dir = tempfile::tempdir().unwrap();
    let mut reaches_inside = create_plan();
    reaches_inside["steps"][0]["sql"] =
        "INSERT INTO todos (title, owner_id) SELECT value, :auth_user FROM _tud_meta WHERE key = :title RETURNING id".into();
    let mut binds_more = create_plan();
    binds_more["steps"][0]["sql"] =
        "INSERT INTO todos (title, owner_id) VALUES (:title, :someone) RETURNING id".into();
    let mut no_schema_change = binds_more.clone();
    no_schema_change["ddl"] = json!([]);
    let w = world(dir.path(), vec![reaches_inside, binds_more, no_schema_change], None);
    let post = request("POST", "/todos", Some(7), Some(json!({"title": "x"})));

    for _ in 0..2 {
        let refused = w.app.serve(&post, &Hints::default()).unwrap_err();
        assert_eq!(refused.status, 422);
        assert_eq!(refused.code, "compile_failed");
    }
    // Both changed the schema, so both were undone.
    assert_eq!(*w.seen.undone.lock().unwrap(), [14, 14]);
    // The third changed nothing, so there is nothing to undo.
    assert_eq!(w.app.serve(&post, &Hints::default()).unwrap_err().code, "compile_failed");
    assert_eq!(w.seen.undone.lock().unwrap().len(), 2);
    assert!(std::fs::read_dir(&w.contracts).unwrap().next().is_none());
}

#[test]
fn refusals_reach_the_client() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(
        dir.path(),
        vec![
            json!({"outcome": "refuse", "reason": "duplicate", "message": "Tasks are the todos table.", "same_as": "todos"}),
            json!({"outcome": "refuse", "reason": "ambiguous", "message": "Say what an order holds."}),
            json!({"outcome": "refuse", "reason": "unsupported", "message": "That needs an email to be sent."}),
        ],
        None,
    );
    let serve = |path: &str, user| {
        w.app
            .serve(&request("GET", path, user, None), &Hints::default())
            .unwrap_err()
    };

    let e = serve("/tasks", Some(7));
    assert_eq!((e.status, e.code), (404, "unknown_route"));
    assert_eq!(e.details.unwrap()["did_you_mean"], "/todos");
    let e = serve("/orders", Some(7));
    assert_eq!((e.status, e.code), (422, "needs_rule"));
    assert_eq!(e.message, "Say what an order holds.");
    let e = serve("/signup", Some(7));
    assert_eq!((e.status, e.code), (422, "unsupported"));

    // Nobody signed in: nothing is compiled, since a new table would have no owner.
    let e = serve("/notes", None);
    assert_eq!((e.status, e.code), (401, "unauthenticated"));
    // The script is used up, which stands for a compiler that fails.
    let e = serve("/notes", Some(7));
    assert_eq!((e.status, e.code), (502, "compile_failed"));
    assert_eq!(w.seen.briefs.lock().unwrap().len(), 4);
}

#[test]
fn served_writes_wait_for_a_compilation_and_reads_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let (started_tx, started) = channel();
    let (go_on, go_on_rx) = channel();
    let mut w = world(dir.path(), vec![create_plan(), list_plan()], None);
    // Compile the two todo routes, then swap in a compiler that pauses.
    let post = request("POST", "/todos", Some(7), Some(json!({"title": "first"})));
    w.app.serve(&post, &Hints::default()).unwrap();
    w.app
        .serve(&request("GET", "/todos", Some(7), None), &Hints::default())
        .unwrap();
    let paused = Scripted {
        db: w.db.clone(),
        answers: Mutex::new(VecDeque::from([json!({"outcome": "refuse", "reason": "ambiguous", "message": "?"})])),
        seen: w.seen.clone(),
        pause: Some((Mutex::new(started_tx), Mutex::new(go_on_rx))),
    };
    Arc::get_mut(&mut w.app).unwrap().explore =
        Some(Explore::new(Box::new(paused), w.contracts.clone(), dir.path().join("none")));

    let app = w.app.clone();
    let compiling = std::thread::spawn(move || {
        app.serve(&request("GET", "/notes", Some(7), None), &Hints::default())
    });
    started.recv_timeout(Duration::from_secs(5)).unwrap();

    // A read goes straight through.
    let (reply, _) = w
        .app
        .serve(&request("GET", "/todos", Some(7), None), &Hints::default())
        .unwrap();
    assert_eq!(reply.body.as_array().unwrap().len(), 1);

    // A write waits.
    let written = Arc::new(AtomicBool::new(false));
    let (app, flag) = (w.app.clone(), written.clone());
    let writing = std::thread::spawn(move || {
        let post = request("POST", "/todos", Some(7), Some(json!({"title": "second"})));
        let reply = app.serve(&post, &Hints::default());
        flag.store(true, Ordering::SeqCst);
        reply
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(!written.load(Ordering::SeqCst), "the write didn't wait");

    go_on.send(()).unwrap();
    assert_eq!(compiling.join().unwrap().unwrap_err().code, "needs_rule");
    let (reply, _) = writing.join().unwrap().unwrap();
    assert_eq!(reply.body["title"], "second");
}

#[tokio::test]
async fn the_gateway_marks_the_call_that_compiled() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path(), vec![create_plan()], None);
    let router = server::router(w.app.clone());
    let call = |body: &'static str| {
        let router = router.clone();
        async move {
            let request = HttpRequest::builder()
                .method("POST")
                .uri("/todos")
                .header("TLB-Dev-User", "7")
                .header("TLB-Intent", "add a todo")
                .header("TLB-Returns", r#"{"type":"object","properties":{"done":{"type":"boolean"}}}"#)
                .body(Body::from(body))
                .unwrap();
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let compiled = response.headers().contains_key("tlb-compiled");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, compiled, serde_json::from_slice::<Value>(&bytes).unwrap())
        }
    };
    let (status, compiled, body) = call(r#"{"title": "buy milk"}"#).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(compiled);
    assert_eq!(body["done"], false);
    let (status, compiled, _) = call(r#"{"title": "again"}"#).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(!compiled);
    let brief = w.seen.briefs.lock().unwrap()[0].clone();
    assert_eq!(brief["hints"]["intent"], "add a todo");
    assert_eq!(brief["hints"]["returns"]["properties"]["done"]["type"], "boolean");
}
