//! The example contracts in examples/shop: an endpoint whose logic is a script.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use tlb::contract::Contract;
use tlb::error::ApiError;
use tlb::executor::{Reply, Request};
use tlb::explore::Hints;
use tlb::policy::Policy;
use tlb::registry::{Endpoint, Registry};
use tlb::server::App;
use tlb::store::SqliteStore;
use tlb::verify;

fn example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/shop")
}

fn database(dir: &Path) -> PathBuf {
    let db = dir.join("shop.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(&std::fs::read_to_string(example().join("schema.sql")).unwrap())
        .unwrap();
    db
}

fn app(dir: &Path) -> App {
    let store = SqliteStore::open(&database(dir)).unwrap();
    let registry = Registry::load(&example().join("tlb/contracts"), &store).unwrap();
    assert_eq!(registry.endpoints().len(), 3);
    App::new(registry, store, true, None)
}

fn request(method: &str, path: &str, user: i64, body: Option<Value>) -> Request {
    Request {
        method: method.into(),
        path: path.into(),
        query: Vec::new(),
        body,
        user: Some(user.into()),
        role: None,
    }
}

fn serve(app: &App, method: &str, path: &str, user: i64, body: Option<Value>) -> Result<Reply, ApiError> {
    app.serve(&request(method, path, user, body), &Hints::default()).map(|(reply, _)| reply)
}

fn count(db: &Path, sql: &str) -> i64 {
    rusqlite::Connection::open(db).unwrap().query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn a_script_guards_two_writes() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let db = dir.path().join("shop.sqlite");
    let order = serve(&app, "POST", "/orders", 7, Some(json!({"item": "lamp", "total": 40}))).unwrap();
    assert_eq!(order.body, json!({"id": 1, "item": "lamp", "total": 40.0, "status": "open"}));

    // Not paid yet: the script refuses, with its own code, and nothing is written.
    let e = serve(&app, "POST", "/orders/1/refund", 7, None).unwrap_err();
    assert_eq!((e.status, e.code, e.message.as_str()), (409, "not_paid", "Only a paid order can be refunded."));
    assert_eq!(e.body()["error"]["code"], "not_paid");
    assert_eq!(count(&db, "SELECT count(*) FROM refunds"), 0);

    serve(&app, "POST", "/orders/1/pay", 7, None).unwrap();
    // Someone else's order isn't there for them, whatever its state.
    let e = serve(&app, "POST", "/orders/1/refund", 8, None).unwrap_err();
    assert_eq!((e.status, e.code), (404, "not_found"));

    let reply = serve(&app, "POST", "/orders/1/refund", 7, Some(json!({"reason": "arrived broken"}))).unwrap();
    assert_eq!(reply.status, 201);
    assert_eq!(reply.contract, "orders.refund@1");
    assert_eq!(reply.body["amount"], 40.0);
    assert_eq!(reply.body["order_id"], 1);
    assert_eq!(reply.body["reason"], "arrived broken");
    assert_eq!(count(&db, "SELECT count(*) FROM orders WHERE status = 'refunded'"), 1);

    let e = serve(&app, "POST", "/orders/1/refund", 7, None).unwrap_err();
    assert_eq!((e.status, e.code), (409, "already_refunded"));
    assert_eq!(count(&db, "SELECT count(*) FROM refunds"), 1);
    // The input is checked before the script sees it.
    let e = serve(&app, "POST", "/orders/1/refund", 7, Some(json!({"amount": 1000}))).unwrap_err();
    assert_eq!((e.status, e.code), (422, "invalid_input"));
}

/// The refund contract with its script replaced.
fn refund_with(script: &str, change: impl FnOnce(&mut Contract)) -> Contract {
    let text = std::fs::read_to_string(example().join("tlb/contracts/orders.refund.yaml")).unwrap();
    let mut contract: Contract = serde_yaml_ng::from_str(&text).unwrap();
    contract.steps.last_mut().unwrap().script = Some(script.to_string());
    change(&mut contract);
    contract
}

#[test]
fn a_script_that_stops_halfway_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let store = SqliteStore::open(&db).unwrap();
    let mut registry = Registry::load(&example().join("tlb/contracts"), &store).unwrap();
    let run = |registry: &Registry, user: i64| {
        tlb::executor::run(registry, &store, &Policy::default(), &request("POST", "/orders/1/refund", user, None))
    };
    tlb::executor::run(&registry, &store, &Policy::default(), &request("POST", "/orders", 7, Some(json!({"item": "lamp", "total": 40})))).unwrap();

    for (script, status, code) in [
        // Refuses after writing.
        ("db.run('mark_refunded', { id: input.id }); fail(409, 'changed_my_mind', 'No.');", 409, "changed_my_mind"),
        // Throws after writing.
        ("db.run('mark_refunded', { id: input.id }); throw new Error('oops');", 500, "internal"),
        // A statement refused by the schema: no such order to refund.
        ("db.run('mark_refunded', { id: input.id }); return db.run('add_refund', { order_id: 999, amount: 1, reason: null });", 409, "conflict"),
        // Never ends.
        ("db.run('mark_refunded', { id: input.id }); for (;;) {}", 500, "internal"),
        // Tries to be someone else, and to run what it wasn't given.
        ("return db.run('order', { id: input.id, auth_user: 8 });", 500, "internal"),
        ("return db.run('refund', {});", 500, "internal"),
        ("return db.run('order', {});", 500, "internal"),
    ] {
        registry.replace(Endpoint::new(refund_with(script, |_| {}), &store).unwrap()).unwrap();
        let e = run(&registry, 7).unwrap_err();
        assert_eq!((e.status, e.code), (status, code), "{script}");
        // What went wrong inside stays inside.
        assert!(!e.message.contains("oops") && !e.message.contains("auth_user"), "{}", e.message);
        assert_eq!(count(&db, "SELECT count(*) FROM orders WHERE status = 'open'"), 1, "{script}");
        assert_eq!(count(&db, "SELECT count(*) FROM refunds"), 0, "{script}");
    }
    // A script may deal with a failed statement itself.
    let caught = "try { db.run('add_refund', { order_id: 999, amount: 1, reason: null }); } catch (e) { return { failed: true }; }";
    registry.replace(Endpoint::new(refund_with(caught, |_| {}), &store).unwrap()).unwrap();
    assert_eq!(run(&registry, 7).unwrap().body, json!({"failed": true}));
}

#[test]
fn scripts_are_checked_like_statements() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let store = SqliteStore::open(&db).unwrap();
    let policy = Policy::default();
    let registry = Registry::load(&example().join("tlb/contracts"), &store).unwrap();
    for (user, paid) in [(7, true), (8, true), (8, false)] {
        let made = tlb::executor::run(&registry, &store, &policy, &request("POST", "/orders", user, Some(json!({"item": "x", "total": 5})))).unwrap();
        if paid {
            let pay = format!("/orders/{}/pay", made.body["id"]);
            tlb::executor::run(&registry, &store, &policy, &request("POST", &pay, user, None)).unwrap();
        }
    }
    let sample = request("POST", "/orders/1/refund", 7, None);

    // The example passes the stranger test: someone who owns nothing gets nothing and changes nothing.
    let (good, _) = registry.find("POST", "/orders/1/refund").unwrap();
    assert_eq!(verify::isolated(&store, &policy, good, &sample), Ok(()));
    assert_eq!(count(&db, "SELECT count(*) FROM refunds"), 0);

    // The same script over statements that forget whose order it is does not.
    let leaky = refund_with(
        good.contract.steps[3].script.as_deref().unwrap(),
        |c| {
            c.steps[0].sql = "SELECT id, total, status FROM orders WHERE id = :id AND :auth_user IS NOT NULL".into();
            c.steps[1].sql = "UPDATE orders SET status = 'refunded' WHERE id = :id AND :auth_user IS NOT NULL".into();
        },
    );
    let leaky = Endpoint::new(leaky, &store).unwrap();
    let why = verify::isolated(&store, &policy, &leaky, &sample).unwrap_err();
    assert!(why.contains("rows they don't own"), "{why}");
    assert_eq!(count(&db, "SELECT count(*) FROM orders WHERE status = 'refunded'"), 0);

    // What can't be loaded, and why.
    let bad = |contract: Contract| format!("{:#}", Endpoint::new(contract, &store).err().expect("should not load"));
    assert!(bad(refund_with("return (;", |_| {})).contains("isn't JavaScript"));
    assert!(bad(refund_with("return 1;", |c| c.steps[0].sql = "SELECT * FROM _tud_meta".into())).contains("step order"));
    assert!(bad(refund_with("return 1;", |c| c.steps[0].sql = "DROP TABLE orders".into())).contains("step order"));
    assert!(bad(refund_with("return 1;", |c| c.output.body = json!("$order"))).contains("runs in its turn"));
    assert!(bad(refund_with("return 1;", |c| c.steps[3].sql = "SELECT 1".into())).contains("both sql and a script"));
    assert!(bad(refund_with("return 1;", |c| c.steps[3].run = tlb::contract::Run::Called)).contains("only a statement can be called"));
    assert!(bad(refund_with("return 1;", |c| { c.steps.pop(); c.output.body = Value::Null; })).contains("no script is there to call it"));
    assert!(bad(refund_with("return 1;", |c| c.steps[1].sql = "UPDATE orders SET status = 'x' WHERE owner_id = :auth_boss".into())).contains(":auth_boss"));
    // A GET may only read, through a script as much as without one.
    assert!(bad(refund_with("return 1;", |c| c.route.method = "GET".into())).contains("may only read"));
}

#[test]
fn the_contracts_can_be_written_out_as_a_project() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(dir.path())).unwrap();
    let registry = Registry::load(&example().join("tlb/contracts"), &store).unwrap();
    let schema = store.schema_sql().unwrap();
    assert_eq!(schema.len(), 2);
    let out = dir.path().join("out");
    let policy: Policy = toml::from_str("[routes]\ndeny = [\"/orders/*/pay\"]").unwrap();
    let ejected = tlb::eject::eject(&out, "shop", &registry, &policy, &schema).unwrap();
    assert_eq!(ejected.handlers, 2);
    assert_eq!(ejected.notes.len(), 2, "{:?}", ejected.notes);
    assert!(ejected.notes.iter().any(|n| n.contains("orders.pay is left out: the policy")));
    assert!(ejected.notes.iter().any(|n| n.contains("orders.refund has a script")));

    let read = |file: &str| std::fs::read_to_string(out.join(file)).unwrap_or_else(|_| panic!("no {file}"));
    let create = read("src/handlers/orders_create.rs");
    assert!(create.contains("let caller = call.caller()?;"), "{create}");
    assert!(create.contains("INSERT INTO orders (item, total, owner_id)"), "{create}");
    assert!(create.contains("let s_order = tx.one(\"order\", ORDER, &mut p, &[])?;"), "{create}");
    assert!(create.contains("Ok(Reply::new(201, s_order))"), "{create}");
    let refund = read("src/handlers/orders_refund.rs");
    assert!(refund.contains("//     if (order.status !== \"paid\")") && refund.contains("501"), "{refund}");
    let main = read("src/main.rs");
    assert!(main.contains("\"/orders/{id}/refund\"") && !main.contains("orders_pay"), "{main}");
    assert!(read("migrations/0001_schema.sql").contains("CREATE TABLE refunds"));
    assert!(read("README.md").contains("To finish by hand"));
    assert!(read("Cargo.toml").contains("name = \"shop\""));
    assert!(!read("src/runtime.rs").is_empty());

    // A folder with something in it is left alone.
    let again = tlb::eject::eject(&out, "shop", &registry, &policy, &schema);
    assert!(again.unwrap_err().to_string().contains("isn't empty"));
}
