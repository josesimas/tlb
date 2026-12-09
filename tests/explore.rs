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
use tlb::policy::Policy;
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
    world_with(dir, answers, pause, "")
}

/// The same, under a policy.
fn world_with(
    dir: &Path,
    answers: Vec<Value>,
    pause: Option<(Sender<()>, Receiver<()>)>,
    policy: &str,
) -> World {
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
    let mut explore = Explore::new(Box::new(compiler), dir.join("tlb"));
    // The tests ask for the same route again and again, and mean it.
    explore.refusal_ttl = Duration::ZERO;
    let mut app = App::new(registry, store, true, Some(explore));
    std::fs::write(dir.join("tlb/policy.toml"), policy).unwrap();
    app.policy = Policy::load(&dir.join("tlb/policy.toml")).unwrap();
    World {
        app: Arc::new(app),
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
        role: None,
    }
}

#[test]
fn a_miss_becomes_a_contract() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path(), vec![create_plan(), list_plan()], None);
    let hints = Hints {
        intent: Some("add a todo".into()),
        returns: None,
        create: false,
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
    assert_eq!(brief["params"], json!(["title", "auth_user", "auth_role"]));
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
    assert_eq!(e.did_you_mean.as_deref(), Some("/todos"));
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
        Some(Explore::new(Box::new(paused), dir.path().join("tlb")));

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

fn products_plan() -> Value {
    json!({
        "outcome": "plan",
        "steps": [{ "name": "row", "expect": "one",
            "sql": "INSERT INTO products (name, cost) VALUES (:name, :cost) RETURNING id, name" }],
        "input": { "body": { "type": "object", "required": ["name"], "additionalProperties": false,
            "properties": { "name": { "type": "string" }, "cost": { "type": "number" } } } },
        "output": { "status": 201, "body": "$row" },
        "tables": { "reads": [], "writes": ["products"] },
        "op_id": 20,
        "ddl": ["CREATE TABLE products (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, cost REAL)"]
    })
}

fn select_plan(sql: &str) -> Value {
    let mut plan = list_plan();
    plan["steps"][0]["sql"] = sql.into();
    plan
}

fn error(w: &World, request: &Request) -> tlb::error::ApiError {
    w.app.serve(request, &Hints::default()).unwrap_err()
}

#[test]
fn a_plan_that_reaches_other_callers_rows_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut written_in = create_plan();
    written_in["steps"][0]["sql"] =
        "INSERT INTO todos (title, owner_id) VALUES ('buy milk', :auth_user) RETURNING id, title".into();
    let mut drops = create_plan();
    drops["ddl"] = json!([TODOS, "DROP TABLE _tud_meta"]);
    let mut update = select_plan("UPDATE todos SET done = 1 WHERE id = :id RETURNING id");
    update["steps"][0]["name"] = "row".into();
    update["steps"][0]["expect"] = "one".into();
    update["output"]["body"] = "$row".into();
    update["input"] = json!({"path": {"type": "object", "properties": {"id": {"type": "integer"}}}});
    let mut update_all = update.clone();
    update_all["steps"][0]["sql"] =
        "UPDATE todos SET done = 1 WHERE id = :id AND :auth_user IS NOT NULL RETURNING id".into();
    let w = world(
        dir.path(),
        vec![
            written_in,
            drops,
            create_plan(),
            // Lists everyone's rows without naming the caller at all.
            select_plan("SELECT id, title FROM todos ORDER BY id"),
            // Names the caller, and still lists everyone's rows.
            select_plan("SELECT id, title FROM todos WHERE :auth_user IS NOT NULL ORDER BY id"),
            // Counts them, which says as much.
            select_plan("SELECT count(*) AS n FROM todos WHERE :auth_user IS NOT NULL"),
            update,
            update_all,
            list_plan(),
        ],
        None,
    );
    let post = request("POST", "/todos", Some(7), Some(json!({"title": "buy milk"})));
    let get = request("GET", "/todos", Some(8), None);
    let patch = request("PATCH", "/todos/1", Some(8), None);

    let e = error(&w, &post);
    assert!(e.message.contains("written into its SQL"), "{}", e.message);
    let e = error(&w, &post);
    assert!(e.message.contains("other than an addition"), "{}", e.message);
    assert_eq!(*w.seen.undone.lock().unwrap(), [14, 14]);
    w.app.serve(&post, &Hints::default()).unwrap();

    let e = error(&w, &get);
    assert_eq!(e.code, "compile_failed");
    assert!(e.message.contains("no step binds :auth_user"), "{}", e.message);
    for _ in 0..2 {
        let e = error(&w, &get);
        assert!(e.message.contains("depends on rows they don't own"), "{}", e.message);
    }
    let e = error(&w, &patch);
    assert!(e.message.contains("no step binds :auth_user"), "{}", e.message);
    let e = error(&w, &patch);
    assert!(e.message.contains("changes rows they don't own"), "{}", e.message);
    // None of those changed the schema, so nothing more was undone; and the row is as it was.
    assert_eq!(w.seen.undone.lock().unwrap().len(), 2);

    let (reply, compiled) = w.app.serve(&get, &Hints::default()).unwrap();
    assert!(compiled);
    assert_eq!(reply.body, json!([]));
    let (reply, _) = w
        .app
        .serve(&request("GET", "/todos", Some(7), None), &Hints::default())
        .unwrap();
    assert_eq!(reply.body, json!([{"id": 1, "title": "buy milk", "done": false}]));
}

const SHOP: &str = r#"
[defaults]
new_entities = "deny"

[entity.products]
private = ["cost"]
read = "public"
write = "role:admin"

[routes]
deny = ["/admin/**"]
"#;

#[test]
fn the_policy_decides_what_may_exist_and_who_may_call() {
    let dir = tempfile::tempdir().unwrap();
    let w = world_with(
        dir.path(),
        vec![
            products_plan(),
            select_plan("SELECT id, name, cost FROM products ORDER BY id"),
            select_plan("SELECT id, name FROM products ORDER BY id"),
        ],
        None,
        SHOP,
    );
    let admin = |r: Request| Request { role: Some("admin".into()), ..r };
    let post = request("POST", "/products", Some(7), Some(json!({"name": "lamp", "cost": 4.5})));
    let get = request("GET", "/products", Some(8), None);

    // Refused before the compiler hears of it: a closed path, an entity the policy doesn't
    // name, and a caller without the role.
    for denied in [
        request("GET", "/admin/users", Some(7), None),
        request("GET", "/notes", Some(7), None),
        post.clone(),
    ] {
        let e = error(&w, &denied);
        assert_eq!((e.status, e.code), (403, "forbidden"), "{}", denied.path);
    }
    assert!(w.seen.briefs.lock().unwrap().is_empty());

    let (reply, compiled) = w.app.serve(&admin(post.clone()), &Hints::default()).unwrap();
    assert!(compiled);
    assert_eq!(reply.body, json!({"id": 1, "name": "lamp"}));
    let brief = w.seen.briefs.lock().unwrap()[0].clone();
    // Nobody owns a product.
    assert_eq!(brief["policy"], json!({"entity": "products"}));
    assert!(brief["rules"].as_str().unwrap().contains("unsupported: products.cost."));
    let text = std::fs::read_to_string(w.contracts.join("products.create.yaml")).unwrap();
    assert!(text.contains("auth: role:admin"), "{text}");
    // The contract is there now, and still only for admins.
    assert_eq!(error(&w, &post).status, 403);
    assert_eq!(error(&w, &request("POST", "/products", None, post.body.clone())).status, 401);

    // A private column stays out of every contract.
    let e = error(&w, &get);
    assert!(e.message.contains("products.cost, which the policy keeps private"), "{}", e.message);
    let (_, compiled) = w.app.serve(&get, &Hints::default()).unwrap();
    assert!(compiled);
    // Reading is public: no caller needed.
    let (reply, _) = w
        .app
        .serve(&request("GET", "/products", None, None), &Hints::default())
        .unwrap();
    assert_eq!(reply.body, json!([{"id": 1, "name": "lamp"}]));

    // The policy is read on every call, so tightening it closes contracts that exist.
    let store = SqliteStore::open(&w.db).unwrap();
    let registry = Registry::load(&w.contracts, &store).unwrap();
    let mut frozen = App::new(registry, store, true, None);
    std::fs::write(dir.path().join("p.toml"), "[entity.products]\nread = \"user\"\nwrite = \"deny\"").unwrap();
    frozen.policy = Policy::load(&dir.path().join("p.toml")).unwrap();
    let serve = |r: Request| frozen.serve(&r, &Hints::default());
    assert_eq!(serve(request("GET", "/products", None, None)).unwrap_err().status, 401);
    assert!(serve(request("GET", "/products", Some(9), None)).is_ok());
    assert_eq!(serve(admin(post)).unwrap_err().status, 403);
}

#[test]
fn a_slip_is_not_compiled_and_refusals_are_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let refuse = json!({"outcome": "refuse", "reason": "ambiguous", "message": "Say more."});
    let mut w = world(dir.path(), vec![create_plan(), refuse.clone(), refuse.clone(), refuse], None);
    let explore = Arc::get_mut(&mut w.app).unwrap().explore.as_mut().unwrap();
    explore.refusal_ttl = Duration::from_secs(60);
    explore.compiles_per_minute = 3;
    let post = request("POST", "/todos", Some(7), Some(json!({"title": "x"})));
    w.app.serve(&post, &Hints::default()).unwrap();

    for (path, meant) in [("/todoss", "/todos"), ("/todo/5", "/todos/5"), ("/tdoos", "/todos")] {
        let e = error(&w, &request("GET", path, Some(7), None));
        assert_eq!((e.status, e.code), (404, "unknown_route"));
        assert_eq!(e.did_you_mean.as_deref(), Some(meant));
        assert_eq!(e.body()["error"]["did_you_mean"], meant);
    }
    assert_eq!(w.seen.briefs.lock().unwrap().len(), 1);

    // The client says the name is meant, so the compiler is asked. Once: the refusal is kept.
    let meant = Hints { create: true, ..Hints::default() };
    let todo = request("GET", "/todo", Some(7), None);
    for _ in 0..3 {
        assert_eq!(w.app.serve(&todo, &meant).unwrap_err().code, "needs_rule");
    }
    assert_eq!(w.seen.briefs.lock().unwrap().len(), 2);
    // The same route asked for with other fields is asked about afresh.
    let narrowed = Request { query: vec![("done".into(), "true".into())], ..todo.clone() };
    assert_eq!(w.app.serve(&narrowed, &meant).unwrap_err().code, "needs_rule");
    assert_eq!(w.seen.briefs.lock().unwrap().len(), 3);

    // A caller gets so many compilations a minute, and others aren't held up by them.
    let e = error(&w, &request("GET", "/orders", Some(7), None));
    assert_eq!((e.status, e.code), (429, "too_many_compilations"));
    assert_eq!(error(&w, &request("GET", "/orders", Some(8), None)).code, "needs_rule");
    assert_eq!(w.seen.briefs.lock().unwrap().len(), 4);
}

#[test]
fn each_contract_gets_a_test_that_can_be_run_again() {
    use tlb::verify::SavedTest;
    let dir = tempfile::tempdir().unwrap();
    let mut summary = select_plan(
        "SELECT count(*) AS total, coalesce(sum(done), 0) AS done FROM todos WHERE owner_id = :auth_user",
    );
    summary["steps"][0]["expect"] = "one".into();
    let w = world(dir.path(), vec![create_plan(), list_plan(), summary], None);
    let post = request("POST", "/todos", Some(7), Some(json!({"title": "buy milk"})));
    w.app.serve(&post, &Hints::default()).unwrap();
    w.app.serve(&request("GET", "/todos", Some(7), None), &Hints::default()).unwrap();
    // `done` is true or false in a todo, and a number where it is a count of them.
    let (reply, _) = w
        .app
        .serve(&request("GET", "/todos/summary", Some(7), None), &Hints::default())
        .unwrap();
    assert_eq!(reply.body, json!({"total": 1, "done": 0}));

    let load = |id: &str| -> SavedTest {
        let file = dir.path().join(format!("tlb/tests/{id}.test.yaml"));
        serde_yaml_ng::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    };
    let (create, list) = (load("todos.create"), load("todos.list"));
    assert_eq!(create.request.body, post.body);
    assert_eq!(create.user, json!(7));

    let store = SqliteStore::open(&w.db).unwrap();
    let registry = Registry::load(&w.contracts, &store).unwrap();
    let policy = Policy::default();
    assert_eq!(create.run(&registry, &store, &policy), Ok(()));
    assert_eq!(list.run(&registry, &store, &policy), Ok(()));
    // Running them kept nothing.
    let rows: i64 = rusqlite::Connection::open(&w.db)
        .unwrap()
        .query_row("SELECT count(*) FROM todos", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);

    // A contract edited by hand into a leak is caught by its test.
    let file = w.contracts.join("todos.list.yaml");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("owner_id = :auth_user"));
    std::fs::write(&file, text.replace("owner_id = :auth_user", ":auth_user IS NOT NULL")).unwrap();
    let registry = Registry::load(&w.contracts, &store).unwrap();
    let e = list.run(&registry, &store, &policy).unwrap_err();
    assert!(e.contains("depends on rows they don't own"), "{e}");
    assert_eq!(create.run(&registry, &store, &policy), Ok(()));
}

#[tokio::test]
async fn the_gateway_takes_signed_tokens() {
    use tlb::auth::{Tokens, now};
    const SECRET: &str = "a-secret-that-is-long-enough-to-use";
    let dir = tempfile::tempdir().unwrap();
    let mut w = world_with(dir.path(), vec![products_plan()], None, SHOP);
    let app = Arc::get_mut(&mut w.app).unwrap();
    app.tokens = Some(Tokens::new(SECRET).unwrap());
    app.dev_auth = false;
    let router = server::router(w.app.clone());
    let tokens = Tokens::new(SECRET).unwrap();
    let admin = tokens.sign(&json!({"sub": "7", "role": "admin", "exp": now() + 60}));
    let user = tokens.sign(&json!({"sub": "8", "exp": now() + 60}));
    let stale = tokens.sign(&json!({"sub": "7", "role": "admin", "exp": now() - 1}));

    let call = |authorization: Option<String>, dev_user: Option<&'static str>| {
        let router = router.clone();
        async move {
            let mut request = HttpRequest::builder().method("POST").uri("/products");
            if let Some(a) = authorization {
                request = request.header("Authorization", a);
            }
            if let Some(u) = dev_user {
                request = request.header("TLB-Dev-User", u).header("TLB-Dev-Role", "admin");
            }
            let response = router
                .oneshot(request.body(Body::from(r#"{"name": "lamp"}"#)).unwrap())
                .await
                .unwrap();
            response.status()
        }
    };
    assert_eq!(call(None, None).await, StatusCode::UNAUTHORIZED);
    // Without --dev-auth the header means nothing.
    assert_eq!(call(None, Some("7")).await, StatusCode::UNAUTHORIZED);
    assert_eq!(call(Some(format!("Bearer {stale}")), None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(call(Some(format!("Bearer {admin}x")), None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(call(Some(format!("Bearer {user}")), None).await, StatusCode::FORBIDDEN);
    assert!(w.seen.briefs.lock().unwrap().is_empty());
    assert_eq!(call(Some(format!("Bearer {admin}")), None).await, StatusCode::CREATED);
    assert_eq!(call(Some(format!("Bearer {user}")), None).await, StatusCode::FORBIDDEN);
}

/// `POST /todos` grown to take a due date.
fn create_with_due() -> Value {
    json!({
        "outcome": "plan",
        "steps": [{ "name": "row", "expect": "one",
            "sql": "INSERT INTO todos (title, done, due, owner_id) VALUES (:title, coalesce(:done, 0), :due, :auth_user) RETURNING id, title, done, due" }],
        "input": { "body": { "type": "object", "required": ["title"], "additionalProperties": false,
            "properties": { "title": { "type": "string" }, "done": { "type": "boolean" },
                            "due": { "type": ["string", "null"] } } } },
        "output": { "status": 201, "body": "$row" },
        "tables": { "reads": [], "writes": ["todos"] },
        "op_id": 30,
        "ddl": ["ALTER TABLE todos ADD COLUMN due TEXT"]
    })
}

fn list_by_done() -> Value {
    json!({
        "outcome": "plan",
        "steps": [{ "name": "rows", "expect": "many",
            "sql": "SELECT id, title, done FROM todos WHERE owner_id = :auth_user AND (:done IS NULL OR done = :done) ORDER BY id" }],
        "input": { "query": { "type": "object", "additionalProperties": false,
            "properties": { "done": { "type": "boolean" } } } },
        "output": { "status": 200, "body": "$rows" },
        "tables": { "reads": ["todos"], "writes": [] },
        "op_id": 31,
        "ddl": []
    })
}

#[test]
fn a_new_field_extends_the_contract_and_keeps_its_callers() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path(), vec![create_plan(), list_plan(), create_with_due(), list_by_done()], None);
    let serve = |r: Request| w.app.serve(&r, &Hints::default()).unwrap();
    let old = request("POST", "/todos", Some(7), Some(json!({"title": "buy milk"})));
    serve(old.clone());
    serve(request("GET", "/todos", Some(7), None));

    let with_due = request("POST", "/todos", Some(7), Some(json!({"title": "post cards", "due": "2026-12-24"})));
    let (reply, compiled) = serve(with_due.clone());
    assert!(compiled);
    assert_eq!(reply.contract, "todos.create@1.1");
    assert_eq!(reply.body, json!({"id": 2, "title": "post cards", "done": false, "due": "2026-12-24"}));
    // The compiler was shown the contract as it was, and every name it may bind.
    let brief = w.seen.briefs.lock().unwrap()[2].clone();
    assert!(brief["extend"]["steps"][0]["sql"].as_str().unwrap().starts_with("INSERT INTO todos (title, done, owner_id)"));
    assert_eq!(brief["params"], json!(["done", "title", "due", "auth_user", "auth_role"]));
    assert_eq!(brief["related"].as_array().unwrap().len(), 1);

    // Both callers are served by the one contract from now on.
    let (reply, compiled) = serve(old);
    assert!(!compiled);
    assert_eq!(reply.body["due"], Value::Null);
    assert!(!serve(with_due).1);

    // A filter is an extension too, and leaving it out still lists everything.
    let done = Request { query: vec![("done".into(), "true".into())], ..request("GET", "/todos", Some(7), None) };
    let (reply, compiled) = serve(done);
    assert!(compiled);
    assert_eq!(reply.contract, "todos.list@1.1");
    assert_eq!(reply.body, json!([]));
    assert_eq!(serve(request("GET", "/todos", Some(7), None)).0.body.as_array().unwrap().len(), 4);

    // On disk: the revision, the story, a test for each request, and a description.
    let text = std::fs::read_to_string(w.contracts.join("todos.create.yaml")).unwrap();
    assert!(text.contains("revision: 1") && text.contains("tud_op: 14") && text.contains("tud_op: 30"), "{text}");
    for test in ["todos.create.test.yaml", "todos.create.r1.test.yaml", "todos.list.r1.test.yaml"] {
        assert!(dir.path().join("tlb/tests").join(test).exists(), "{test}");
    }
    let api = std::fs::read_to_string(dir.path().join("tlb/openapi.yaml")).unwrap();
    assert!(api.contains("/todos:") && api.contains("todos.list@1.1"), "{api}");
    // The table grew under the list contract too; it was checked again and says so.
    let store = SqliteStore::open(&w.db).unwrap();
    let registry = Registry::load(&w.contracts, &store).unwrap();
    assert!(registry.endpoints().iter().all(|e| e.schema_current == Some(true)));
    for test in tlb::verify::tests_of(&dir.path().join("tlb/tests"), "todos.create") {
        assert_eq!(test.run(&registry, &store, &Policy::default()), Ok(()));
    }
}

#[test]
fn an_extension_that_would_break_a_caller_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut forgets = create_plan();
    forgets["input"]["body"]["properties"] = json!({"title": {"type": "string"}, "note": {"type": "string"}});
    forgets["steps"][0]["sql"] =
        "INSERT INTO todos (title, owner_id) VALUES (:title || coalesce(:note, ''), :auth_user) RETURNING id, title, done".into();
    let mut demands = create_plan();
    demands["input"]["body"]["properties"]["note"] = json!({"type": "string"});
    demands["input"]["body"]["required"] = json!(["title", "note"]);
    let mut retypes = create_plan();
    retypes["input"]["body"]["properties"]["note"] = json!({"type": "string"});
    retypes["input"]["body"]["properties"]["done"] = json!({"type": "integer"});
    let mut answers_less = create_plan();
    answers_less["input"]["body"]["properties"]["note"] = json!({"type": "string"});
    answers_less["steps"][0]["sql"] =
        "INSERT INTO todos (title, done, owner_id) VALUES (:title || coalesce(:note, ''), coalesce(:done, 0), :auth_user) RETURNING id, done".into();
    let mut plans = vec![create_plan()];
    for mut plan in [forgets, demands, retypes, answers_less] {
        plan["ddl"] = json!([]);
        plans.push(plan);
    }
    let w = world(dir.path(), plans, None);
    let old = request("POST", "/todos", Some(7), Some(json!({"title": "buy milk"})));
    w.app.serve(&old, &Hints::default()).unwrap();

    let noted = request("POST", "/todos", Some(7), Some(json!({"title": "x", "note": "y"})));
    for why in ["no longer takes done", "note in the body became required", "done in the body changed type", "lost the field title"] {
        let e = error(&w, &noted);
        assert_eq!((e.status, e.code), (422, "compile_failed"));
        assert!(e.message.contains(why), "{why}: {}", e.message);
    }
    // The contract is as it was.
    let (reply, compiled) = w.app.serve(&old, &Hints::default()).unwrap();
    assert!(!compiled);
    assert_eq!(reply.contract, "todos.create@1");
    assert!(w.seen.undone.lock().unwrap().is_empty());
}

#[test]
fn a_contradiction_is_a_conflict_and_a_bad_value_stays_one() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path(), vec![create_plan()], None);
    w.app
        .serve(&request("POST", "/todos", Some(7), Some(json!({"title": "buy milk"}))), &Hints::default())
        .unwrap();
    let post = |body: Value| error(&w, &request("POST", "/todos", Some(7), Some(body)));

    let e = post(json!({"title": "x", "done": "archived"}));
    assert_eq!((e.status, e.code), (409, "contract_conflict"));
    assert!(e.message.contains("todos.create@1 takes done as boolean, and this sends it as string"), "{}", e.message);
    // A new field doesn't excuse what is wrong with the rest.
    let e = post(json!({"note": "y"}));
    assert_eq!((e.status, e.code), (422, "invalid_input"));
    let e = post(json!({"title": null, "note": "y"}));
    assert_eq!((e.status, e.code), (422, "invalid_input"));
    // Nobody signed in extends nothing.
    let e = error(&w, &request("POST", "/todos", None, Some(json!({"title": "x", "note": "y"}))));
    assert_eq!(e.status, 401);
    assert_eq!(w.seen.briefs.lock().unwrap().len(), 1);

    // Frozen, a field the contract doesn't know is simply refused.
    let store = SqliteStore::open(&w.db).unwrap();
    let registry = Registry::load(&w.contracts, &store).unwrap();
    let frozen = App::new(registry, store, true, None);
    let e = frozen
        .serve(&request("POST", "/todos", Some(7), Some(json!({"title": "x", "note": "y"}))), &Hints::default())
        .unwrap_err();
    assert_eq!((e.status, e.code), (422, "invalid_input"));
}

#[test]
fn calls_are_noted_and_the_contracts_described() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = world(dir.path(), vec![create_plan(), list_plan()], None);
    let log = dir.path().join("tlb/usage.jsonl");
    Arc::get_mut(&mut w.app).unwrap().usage = Some(tlb::usage::Usage::open(&log).unwrap());
    let post = request("POST", "/todos", Some(7), Some(json!({"title": "buy milk"})));
    w.app.serve(&post, &Hints { intent: Some("add a todo".into()), ..Hints::default() }).unwrap();
    w.app.serve(&post, &Hints::default()).unwrap();
    w.app.serve(&request("GET", "/todos", Some(7), None), &Hints::default()).unwrap();
    error(&w, &request("POST", "/todos", None, None));
    error(&w, &request("GET", "/todoss", Some(7), None));

    let all = tlb::usage::summarize(&log).unwrap();
    assert_eq!((all["todos.create"].calls, all["todos.create"].refusals), (3, 1));
    assert_eq!(all["todos.list"].calls, 1);
    assert_eq!(all[""].calls, 1);
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains(r#""route":"/todos""#) && !text.contains("buy milk"), "{text}");

    let api = tlb::openapi::document(&w.app.registry.read().unwrap(), &w.app.store);
    let create = &api["paths"]["/todos"]["post"];
    assert_eq!(create["operationId"], "todos.create");
    assert_eq!(create["summary"], "add a todo");
    assert_eq!(create["requestBody"]["required"], true);
    assert_eq!(create["requestBody"]["content"]["application/json"]["schema"]["properties"]["title"]["type"], "string");
    let row = &create["responses"]["201"]["content"]["application/json"]["schema"];
    assert_eq!(row["properties"]["id"]["type"], "integer");
    assert_eq!(row["properties"]["done"]["type"], "boolean");
    let list = &api["paths"]["/todos"]["get"];
    assert_eq!(list["responses"]["200"]["content"]["application/json"]["schema"]["type"], "array");
    assert_eq!(list["security"], json!([{"bearer": []}]));
}

#[test]
fn a_name_where_an_id_goes_is_a_route_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let mut get = select_plan("SELECT id, title, done FROM todos WHERE id = :id AND owner_id = :auth_user");
    get["steps"][0]["expect"] = "one".into();
    get["input"] = json!({"path": {"type": "object", "properties": {"id": {"type": "integer"}}}});
    let mut summary = select_plan("SELECT count(*) AS total FROM todos WHERE owner_id = :auth_user");
    summary["steps"][0]["expect"] = "one".into();
    let w = world(dir.path(), vec![create_plan(), get, summary], None);
    let serve = |path: &str| w.app.serve(&request("GET", path, Some(7), None), &Hints::default());
    w.app
        .serve(&request("POST", "/todos", Some(7), Some(json!({"title": "buy milk"}))), &Hints::default())
        .unwrap();
    assert_eq!(serve("/todos/1").unwrap().0.contract, "todos.get@1");

    let (reply, compiled) = serve("/todos/summary").unwrap();
    assert!(compiled);
    assert_eq!(reply.contract, "todos.summary@1");
    assert_eq!(reply.body, json!({"total": 1}));
    // Both are there now, and each answers its own.
    assert!(!serve("/todos/summary").unwrap().1);
    assert_eq!(serve("/todos/1").unwrap().0.body["title"], "buy milk");
    assert_eq!(w.seen.briefs.lock().unwrap().len(), 3);

    // Frozen, a word for an id is still just a bad id.
    let store = SqliteStore::open(&w.db).unwrap();
    std::fs::remove_file(w.contracts.join("todos.summary.yaml")).unwrap();
    let registry = Registry::load(&w.contracts, &store).unwrap();
    let frozen = App::new(registry, store, true, None);
    let e = frozen.serve(&request("GET", "/todos/summary", Some(7), None), &Hints::default()).unwrap_err();
    assert_eq!((e.status, e.code), (422, "invalid_input"));
}
