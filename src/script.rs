//! Script steps: the logic SQL is awkward for, such as a guard between two writes. A script is
//! the body of a JavaScript function, run in an engine that can reach nothing but what it is
//! handed: the checked input, the caller, the contract's own statements and a way to refuse.
//! docs/DESIGN.md, section 12.
//!
//! ```js
//! const order = db.run("order", { id: input.id });
//! if (order.status !== "paid") fail(409, "not_paid", "Only a paid order can be refunded.");
//! db.run("mark_refunded", { id: order.id });
//! return db.run("add_refund", { order_id: order.id, amount: order.total });
//! ```

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rquickjs::{CatchResultExt, CaughtError, Context, Function, Runtime};
use serde_json::{Map, Value};

/// The most memory one run may hold.
const MEMORY: usize = 16 * 1024 * 1024;
const STACK: usize = 256 * 1024;
/// How long one run may take, its statements included.
pub const TIME: Duration = Duration::from_secs(2);

/// What a script is given besides its input.
const PRELUDE: &str = r#"
(function (source_input, source_auth) {
    const input = JSON.parse(source_input);
    const auth = JSON.parse(source_auth);
    const db = Object.freeze({
        run(name, params) {
            const answer = JSON.parse(__run(String(name), JSON.stringify(params ?? {})));
            if ("error" in answer) throw new Error(answer.error);
            return answer.ok;
        },
    });
    function fail(status, code, message) {
        __fail(Number(status), String(code), String(message ?? code));
        throw new Error(String(message ?? code));
    }
    const result = __script(input, auth, db, fail);
    return JSON.stringify(result === undefined ? null : result);
})
"#;

#[derive(Debug, Clone, PartialEq)]
pub enum ScriptError {
    /// The script refused the call with `fail(status, code, message)`.
    Refused { status: u16, code: String, message: String },
    /// A statement it ran failed, and it didn't deal with that. The host says how.
    Statement,
    /// It threw, ran out of time or memory, or isn't a script at all.
    Broken(String),
}

/// Runs a statement of the contract by name, with the values the script gives it. Err is a
/// message for the script; the host keeps what really went wrong.
pub type Call<'a> = dyn FnMut(&str, Map<String, Value>) -> Result<Value, String> + 'a;

/// Wraps the body of a script as the function it is the body of.
fn wrapped(source: &str) -> String {
    format!("globalThis.__script = function (input, auth, db, fail) {{\n{source}\n}};")
}

/// Whether the source is JavaScript at all. The body isn't run, and has nothing to reach.
pub fn check(source: &str) -> Result<(), String> {
    let runtime = Runtime::new().map_err(|e| e.to_string())?;
    runtime.set_memory_limit(MEMORY);
    let deadline = Instant::now() + TIME;
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() > deadline)));
    let context = Context::full(&runtime).map_err(|e| e.to_string())?;
    context.with(|ctx| {
        ctx.eval::<(), _>(wrapped(source))
            .catch(&ctx)
            .map_err(|e| message(&e))
    })
}

/// Runs a script to its result.
pub fn run(source: &str, input: &Value, auth: &Value, call: &mut Call<'_>) -> Result<Value, ScriptError> {
    let broken = |e: rquickjs::Error| ScriptError::Broken(e.to_string());
    let runtime = Runtime::new().map_err(broken)?;
    runtime.set_memory_limit(MEMORY);
    runtime.set_max_stack_size(STACK);
    let deadline = Instant::now() + TIME;
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() > deadline)));
    let context = Context::full(&runtime).map_err(broken)?;

    // The engine wants functions that could outlive this call, and `call` borrows what can't
    // (the transaction it runs statements in).
    // SAFETY: the pointer is used only by `__run`, which lives in `context`; `context` and
    // `runtime` are dropped before this function returns, while `call` is still borrowed.
    let call: *mut Call<'static> = unsafe { std::mem::transmute(call as *mut Call<'_>) };
    let running = Rc::new(RefCell::new(()));
    // What the host knows about why the script stopped, which the script can't forge.
    let refused: Rc<RefCell<Option<ScriptError>>> = Rc::default();
    let failed = Rc::new(RefCell::new(false));

    let outcome = context.with(|ctx| -> Result<String, String> {
        let thrown = |e: CaughtError<'_>| message(&e);
        let globals = ctx.globals();
        let (failed_here, running_here) = (failed.clone(), running.clone());
        let run = Function::new(ctx.clone(), move |name: String, params: String| -> String {
            *failed_here.borrow_mut() = false;
            // A statement can't start another script, so this is never entered twice.
            let Ok(_one_at_a_time) = running_here.try_borrow_mut() else {
                return serde_json::json!({ "error": "db.run is already running" }).to_string();
            };
            let answer = match serde_json::from_str::<Value>(&params) {
                // SAFETY: see above.
                Ok(Value::Object(params)) => unsafe { (*call)(&name, params) },
                _ => Err("db.run takes the statement's values as an object".to_string()),
            };
            match answer {
                Ok(value) => serde_json::json!({ "ok": value }).to_string(),
                Err(error) => {
                    *failed_here.borrow_mut() = true;
                    serde_json::json!({ "error": error }).to_string()
                }
            }
        })
        .catch(&ctx)
        .map_err(thrown)?;
        globals.set("__run", run).catch(&ctx).map_err(thrown)?;
        let refused_here = refused.clone();
        let fail = Function::new(ctx.clone(), move |status: f64, code: String, message: String| {
            // Refusing is for what the caller did; a script can't claim a server error.
            let status = if (400.0..500.0).contains(&status) { status as u16 } else { 400 };
            *refused_here.borrow_mut() = Some(ScriptError::Refused { status, code, message });
        })
        .catch(&ctx)
        .map_err(thrown)?;
        globals.set("__fail", fail).catch(&ctx).map_err(thrown)?;
        ctx.eval::<(), _>(wrapped(source)).catch(&ctx).map_err(thrown)?;
        let main: Function = ctx.eval(PRELUDE).catch(&ctx).map_err(thrown)?;
        main.call((input.to_string(), auth.to_string())).catch(&ctx).map_err(thrown)
    });
    drop(context);
    drop(runtime);

    match outcome {
        Ok(json) => serde_json::from_str(&json)
            .map_err(|_| ScriptError::Broken("the script's result isn't JSON".into())),
        Err(thrown) => {
            if let Some(refusal) = refused.take() {
                return Err(refusal);
            }
            if failed.take() {
                return Err(ScriptError::Statement);
            }
            Err(ScriptError::Broken(if Instant::now() > deadline {
                format!("the script ran longer than {} s", TIME.as_secs())
            } else {
                thrown
            }))
        }
    }
}

fn message(error: &CaughtError<'_>) -> String {
    match error {
        CaughtError::Exception(e) => e.message().unwrap_or_else(|| "the script threw".into()),
        CaughtError::Value(v) => v
            .as_string()
            .and_then(|s| s.to_string().ok())
            .unwrap_or_else(|| "the script threw".into()),
        CaughtError::Error(e) => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run_with(source: &str, input: Value, call: &mut Call<'_>) -> Result<Value, ScriptError> {
        run(source, &input, &json!({ "user": 7, "role": null }), call)
    }

    fn alone(source: &str, input: Value) -> Result<Value, ScriptError> {
        run_with(source, input, &mut |name, _| Err(format!("no statement {name}")))
    }

    #[test]
    fn computes_from_its_input() {
        assert_eq!(
            alone("return { total: input.items.reduce((s, i) => s + i.price * i.count, 0), by: auth.user };",
                  json!({"items": [{"price": 2.5, "count": 2}, {"price": 1, "count": 3}]})),
            Ok(json!({"total": 8, "by": 7}))
        );
        assert_eq!(alone("", json!({})), Ok(Value::Null));
        assert_eq!(alone("return input.missing;", json!({})), Ok(Value::Null));
    }

    #[test]
    fn runs_statements_through_the_host() {
        let mut asked = Vec::new();
        let result = run_with(
            "const order = db.run('order', { id: input.id });\n\
             if (order.status !== 'paid') fail(409, 'not_paid', 'Only a paid order can be refunded.');\n\
             return db.run('refund', { order_id: order.id, amount: order.total });",
            json!({"id": 42}),
            &mut |name, params| {
                asked.push((name.to_string(), Value::Object(params)));
                Ok(match name {
                    "order" => json!({"id": 42, "status": "paid", "total": 99}),
                    _ => json!({"id": 1}),
                })
            },
        );
        assert_eq!(result, Ok(json!({"id": 1})));
        assert_eq!(
            asked,
            [
                ("order".to_string(), json!({"id": 42})),
                ("refund".to_string(), json!({"order_id": 42, "amount": 99})),
            ]
        );
    }

    #[test]
    fn refuses_and_fails_in_ways_the_host_can_tell_apart() {
        let unpaid = run_with(
            "const o = db.run('order', {}); if (o.status !== 'paid') fail(409, 'not_paid', 'No.'); return o;",
            json!({}),
            &mut |_, _| Ok(json!({"status": "open"})),
        );
        assert_eq!(
            unpaid,
            Err(ScriptError::Refused { status: 409, code: "not_paid".into(), message: "No.".into() })
        );
        // A script can't answer with a server error of its own making.
        let claimed = alone("fail(500, 'boom', 'x');", json!({}));
        assert!(matches!(claimed, Err(ScriptError::Refused { status: 400, .. })));

        // A statement that fails stops the script, unless the script deals with it.
        let mut fails = |_: &str, _: Map<String, Value>| Err::<Value, _>("nothing matches".to_string());
        assert_eq!(run_with("return db.run('order', {});", json!({}), &mut fails), Err(ScriptError::Statement));
        assert_eq!(
            run_with("try { db.run('order', {}); } catch (e) { return e.message; }", json!({}), &mut fails),
            Ok(json!("nothing matches"))
        );

        assert_eq!(
            alone("throw new Error('oops');", json!({})),
            Err(ScriptError::Broken("oops".into()))
        );
        assert!(matches!(alone("return nothing.here;", json!({})), Err(ScriptError::Broken(_))));
    }

    #[test]
    fn is_stopped_when_it_takes_too_much() {
        let forever = alone("for (;;) {}", json!({}));
        assert!(matches!(&forever, Err(ScriptError::Broken(m)) if m.contains("longer than")), "{forever:?}");
        let greedy = alone("const all = []; for (;;) all.push(new Array(100000).fill(1));", json!({}));
        assert!(matches!(greedy, Err(ScriptError::Broken(_))));
        let deep = alone("function f() { return f() + 1; } return f();", json!({}));
        assert!(matches!(deep, Err(ScriptError::Broken(_))));
    }

    #[test]
    fn reaches_nothing_else() {
        for name in ["require", "process", "fetch", "std", "os", "Deno", "globalThis.window"] {
            assert_eq!(alone(&format!("return typeof {name};"), json!({})), Ok(json!("undefined")), "{name}");
        }
        // The input is a copy: changing it changes nothing outside.
        assert_eq!(alone("input.id = 2; auth.user = 1; return [input.id, auth.user];", json!({"id": 1})), Ok(json!([2, 1])));
    }

    #[test]
    fn checks_syntax_without_running() {
        assert_eq!(check("return db.run('x', {});"), Ok(()));
        assert_eq!(check("fail(400, 'never', 'not run');"), Ok(()));
        assert!(check("return (;").is_err());
    }
}
