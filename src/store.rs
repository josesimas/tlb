//! TLB's own way into the SQLite file: one connection that writes, a few that only read, and a
//! guard on all of them. TUD is not involved. docs/DESIGN.md, section 7.4.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::{Map, Value};

use crate::contract::{AUTH_PREFIX, AUTH_ROLE, AUTH_USER, ColumnType, Expect, Run, Step};
use crate::script::{self, ScriptError};

/// How long a statement waits for another writer (TUD compiling, say) before giving up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const READERS: usize = 4;

#[derive(Debug)]
pub enum StoreError {
    /// A script refused the call.
    Refused { status: u16, code: String, message: String },
    /// A step that expects one row found none.
    NotFound { step: String },
    /// A constraint of the schema refused the change.
    Constraint(String),
    /// Something else holds the database.
    Busy,
    /// The guard refused the statement.
    Denied(String),
    /// The contract and the database disagree, or SQLite failed.
    Failed(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Refused { code, message, .. } => write!(f, "refused ({code}): {message}"),
            StoreError::NotFound { step } => write!(f, "step {step} found no row"),
            StoreError::Constraint(m) => write!(f, "{m}"),
            StoreError::Busy => write!(f, "the database is busy"),
            StoreError::Denied(m) => write!(f, "not allowed: {m}"),
            StoreError::Failed(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> StoreError {
        let code = e.sqlite_error_code();
        let message = e.to_string();
        match code {
            Some(ErrorCode::ConstraintViolation) => StoreError::Constraint(message),
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => StoreError::Busy,
            Some(ErrorCode::AuthorizationForStatementDenied) => StoreError::Denied(message),
            // A denied column read is reported as a plain error with this wording.
            _ if message.contains("prohibited") || message.contains("not authorized") => {
                StoreError::Denied(message)
            }
            _ => StoreError::Failed(message),
        }
    }
}

/// What preparing a statement says about it.
#[derive(Debug, Clone, PartialEq)]
pub struct StatementInfo {
    /// The names it binds, without the leading `:`.
    pub params: Vec<String>,
    pub read_only: bool,
    /// The columns of its rows.
    pub columns: Vec<String>,
    /// Those of them that come straight from a table column declared BOOLEAN.
    pub booleans: Vec<String>,
    /// Those that come straight from a table column of any type, not from a sum or a count.
    pub plain: Vec<String>,
    /// The type each of those was declared with.
    pub declared: BTreeMap<String, String>,
    /// Every table column it reads, as SQLite reports them: in what it selects, filters on or
    /// returns.
    pub reads: BTreeSet<(String, String)>,
    /// The tables it inserts into, updates or deletes from.
    pub writes: BTreeSet<String>,
    /// The table columns an UPDATE sets.
    pub updates: BTreeSet<(String, String)>,
}

impl StatementInfo {
    /// Every table it reads or writes.
    pub fn tables(&self) -> BTreeSet<&str> {
        self.reads
            .iter()
            .map(|(t, _)| t.as_str())
            .chain(self.writes.iter().map(String::as_str))
            .collect()
    }
}

/// What the guard saw a statement reach for while it was prepared.
#[derive(Default)]
struct Seen {
    reads: BTreeSet<(String, String)>,
    writes: BTreeSet<String>,
    updates: BTreeSet<(String, String)>,
}

/// A connection and the switch of its guard. The guard is on while a contract's statements are
/// prepared and run, and off for TLB's own statements (BEGIN, COMMIT, reading the schema).
struct Guarded {
    conn: Connection,
    guard: Arc<AtomicBool>,
    /// Filled in by the guard while a statement is being checked.
    seen: Arc<Mutex<Option<Seen>>>,
}

impl Guarded {
    fn open(path: &Path, flags: OpenFlags) -> Result<Guarded, StoreError> {
        let mut conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.set_prepared_statement_cache_capacity(256);
        let guard = Arc::new(AtomicBool::new(false));
        let seen: Arc<Mutex<Option<Seen>>> = Arc::default();
        let (on, notes) = (guard.clone(), seen.clone());
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if !on.load(Ordering::SeqCst) {
                return Authorization::Allow;
            }
            if let Some(seen) = notes.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                match ctx.action {
                    AuthAction::Read { table_name, column_name } => {
                        seen.reads.insert((table_name.into(), column_name.into()));
                    }
                    AuthAction::Update { table_name, column_name } => {
                        seen.writes.insert(table_name.into());
                        seen.updates.insert((table_name.into(), column_name.into()));
                    }
                    AuthAction::Insert { table_name } | AuthAction::Delete { table_name } => {
                        seen.writes.insert(table_name.into());
                    }
                    _ => {}
                }
            }
            authorize(ctx.action)
        }))?;
        Ok(Guarded { conn, guard, seen })
    }

    /// Runs `work` with the guard on.
    fn guarded<T>(&self, work: impl FnOnce(&Connection) -> T) -> T {
        self.guard.store(true, Ordering::SeqCst);
        let out = work(&self.conn);
        self.guard.store(false, Ordering::SeqCst);
        out
    }
}

/// Tables that belong to TUD or to SQLite, which no contract may touch.
pub fn is_internal(table: &str) -> bool {
    let t = table.to_ascii_lowercase();
    t.starts_with("_tud_") || t.starts_with("sqlite_")
}

/// What a contract's statement may do: read and change rows of user tables, and nothing else.
/// Stricter than TUD's guard, since a served statement never has a reason to change the schema.
fn authorize(action: AuthAction<'_>) -> Authorization {
    use AuthAction::*;
    match action {
        Select | Recursive | Function { .. } => Authorization::Allow,
        Read { table_name, .. }
        | Insert { table_name }
        | Update { table_name, .. }
        | Delete { table_name } => {
            if is_internal(table_name) {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        _ => Authorization::Deny,
    }
}

pub struct SqliteStore {
    path: PathBuf,
    writer: Mutex<Guarded>,
    readers: Vec<Mutex<Guarded>>,
    next_reader: AtomicUsize,
}

impl SqliteStore {
    /// Opens a database that already exists, and switches it to write-ahead logging so that
    /// reads go on while something else writes.
    pub fn open(path: &Path) -> Result<SqliteStore, StoreError> {
        if !path.is_file() {
            return Err(StoreError::Failed(format!(
                "no database at {}",
                path.display()
            )));
        }
        let writer = Guarded::open(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mode: String =
            writer
                .conn
                .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::Failed(format!(
                "couldn't switch the database to WAL mode (it is in {mode} mode)"
            )));
        }
        let readers = (0..READERS)
            .map(|_| {
                Guarded::open(
                    path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .map(Mutex::new)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SqliteStore {
            path: path.to_path_buf(),
            writer: Mutex::new(writer),
            readers,
            next_reader: AtomicUsize::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn writer(&self) -> MutexGuard<'_, Guarded> {
        // A call that panicked has rolled back; the connection is still good.
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn reader(&self) -> MutexGuard<'_, Guarded> {
        // A free one if there is one, else the next in turn.
        for r in &self.readers {
            if let Ok(conn) = r.try_lock() {
                return conn;
            }
        }
        let i = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        self.readers[i].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Prepares each statement under the guard, without running it.
    pub fn check(&self, steps: &[Step]) -> Result<Vec<StatementInfo>, StoreError> {
        let db = self.writer();
        steps
            .iter()
            .map(|step| {
                // A script has no statement of its own; the ones it calls are steps too.
                if step.script.is_some() {
                    return Ok(StatementInfo {
                        params: Vec::new(),
                        read_only: true,
                        columns: Vec::new(),
                        booleans: Vec::new(),
                        plain: Vec::new(),
                        declared: BTreeMap::new(),
                        reads: BTreeSet::new(),
                        writes: BTreeSet::new(),
                        updates: BTreeSet::new(),
                    });
                }
                single_statement(&step.sql)
                    .map_err(|m| StoreError::Failed(format!("step {}: {m}", step.name)))?;
                db.guarded(|conn| -> Result<StatementInfo, StoreError> {
                    *db.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(Seen::default());
                    let prepared = conn.prepare(&step.sql);
                    let seen = db
                        .seen
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .unwrap_or_default();
                    let stmt = prepared?;
                    let mut params = Vec::new();
                    for i in 1..=stmt.parameter_count() {
                        match stmt.parameter_name(i) {
                            Some(name) if name.starts_with(':') => {
                                params.push(name[1..].to_string())
                            }
                            other => {
                                return Err(StoreError::Failed(format!(
                                    "parameter {} must be named like :name",
                                    other.unwrap_or("?")
                                )));
                            }
                        }
                    }
                    let plain = stmt
                        .columns()
                        .filter(|c| c.decl_type().is_some())
                        .map(|c| c.name().to_string())
                        .collect();
                    let declared = stmt
                        .columns()
                        .filter_map(|c| Some((c.name().to_string(), c.decl_type()?.to_string())))
                        .collect();
                    let booleans = stmt
                        .columns()
                        .filter(|c| {
                            c.decl_type()
                                .is_some_and(|t| t.to_ascii_uppercase().contains("BOOL"))
                        })
                        .map(|c| c.name().to_string())
                        .collect();
                    Ok(StatementInfo {
                        params,
                        read_only: stmt.readonly(),
                        columns: stmt.column_names().map(|c| c.to_string()).collect(),
                        booleans,
                        plain,
                        declared,
                        reads: seen.reads,
                        writes: seen.writes,
                        updates: seen.updates,
                    })
                })
                .map_err(|e| match e {
                    StoreError::Failed(m) => StoreError::Failed(format!("step {}: {m}", step.name)),
                    StoreError::Denied(m) => StoreError::Denied(format!("step {}: {m}", step.name)),
                    other => other,
                })
            })
            .collect()
    }

    /// Runs the steps in order in one transaction and gives each step's result by name: an
    /// object, an array or null, as its `expect` says. A single-row step also gives later steps
    /// its values, as `:{step}_{column}`.
    pub fn execute(
        &self,
        steps: &[Step],
        params: &BTreeMap<String, Value>,
        read_only: bool,
    ) -> Result<BTreeMap<String, Value>, StoreError> {
        let db = if read_only {
            self.reader()
        } else {
            self.writer()
        };
        // Taking the write lock at the start means a busy database is noticed before any
        // statement has run.
        db.conn.execute_batch(if read_only {
            "BEGIN"
        } else {
            "BEGIN IMMEDIATE"
        })?;
        let result = db.guarded(|conn| run_steps(conn, steps, params));
        match result {
            Ok(results) => match db.conn.execute_batch("COMMIT") {
                Ok(()) => Ok(results),
                Err(e) => {
                    let _ = db.conn.execute_batch("ROLLBACK");
                    Err(e.into())
                }
            },
            Err(e) => {
                let _ = db.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Runs the steps as `execute` does and then undoes them: what would happen, without it
    /// happening.
    pub fn dry_run(
        &self,
        steps: &[Step],
        params: &BTreeMap<String, Value>,
    ) -> Result<BTreeMap<String, Value>, StoreError> {
        let db = self.writer();
        db.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = db.guarded(|conn| run_steps(conn, steps, params));
        let _ = db.conn.execute_batch("ROLLBACK");
        result
    }

    /// Checks that a caller who owns nothing can't reach what others own. `params` are those of
    /// a call by `stranger`, and `owned` the tables whose rows belong to callers, each with the
    /// column that says whose. Two things must hold, and nothing is kept either way:
    ///
    /// - running the steps leaves every row the stranger doesn't own as it was;
    /// - the stranger gets the same answer whether or not those rows exist.
    ///
    /// The second covers lists, single rows and totals alike. Err says which failed.
    pub fn stranger_test(
        &self,
        steps: &[Step],
        params: &BTreeMap<String, Value>,
        owned: &[(String, String)],
        stranger: &Value,
    ) -> Result<(), String> {
        let db = self.writer();
        let stranger = to_sql(stranger);
        let begin = |db: &Guarded| db.conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| e.to_string());
        let rollback = |db: &Guarded| {
            let _ = db.conn.execute_batch("ROLLBACK");
        };
        // What a run gives, in a form two runs can be compared by.
        let outcome = |result: Result<BTreeMap<String, Value>, StoreError>| match result {
            Ok(results) => Ok(serde_json::to_string(&results).unwrap_or_default()),
            Err(StoreError::NotFound { .. }) => Ok("not found".to_string()),
            Err(StoreError::Constraint(_)) => Ok("refused by a constraint".to_string()),
            Err(StoreError::Refused { code, .. }) => Ok(format!("refused: {code}")),
            Err(e) => Err(format!("it fails when another caller runs it: {e}")),
        };

        // A value such as the time can differ between two runs for no reason of the plan's, so
        // a difference has to show twice.
        let mut differs = false;
        for _ in 0..2 {
            begin(&db)?;
            let run = (|| {
                let before = others(&db.conn, owned, &stranger)?;
                let with = outcome(db.guarded(|conn| run_steps(conn, steps, params)))?;
                let after = others(&db.conn, owned, &stranger)?;
                Ok::<_, String>((before == after, with))
            })();
            rollback(&db);
            let (untouched, with) = run?;
            if !untouched {
                return Err("another caller running it changes rows they don't own".into());
            }

            begin(&db)?;
            let run = (|| {
                // Hiding the rows can break references to them, which doesn't matter here.
                db.conn
                    .execute_batch("PRAGMA defer_foreign_keys = ON")
                    .map_err(|e| e.to_string())?;
                for (table, column) in owned {
                    let sql = format!(
                        "DELETE FROM {} WHERE {} IS NOT ?1",
                        quote(table),
                        quote(column)
                    );
                    db.conn
                        .execute(&sql, [&stranger])
                        .map_err(|e| e.to_string())?;
                }
                outcome(db.guarded(|conn| run_steps(conn, steps, params)))
            })();
            rollback(&db);
            differs = with != run?;
            if !differs {
                break;
            }
        }
        if differs {
            return Err("what another caller gets back depends on rows they don't own".into());
        }
        Ok(())
    }

    /// The statements that make the tables and indexes contracts can use, in the order they
    /// were made.
    pub fn schema_sql(&self) -> Result<Vec<String>, StoreError> {
        let db = self.writer();
        let mut stmt = db.conn.prepare(
            "SELECT name, tbl_name, sql FROM sqlite_master WHERE sql IS NOT NULL \
             ORDER BY type = 'table' DESC, rowid",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        let mut statements = Vec::new();
        for row in rows {
            let (name, table, sql) = row?;
            if !is_internal(&name) && !is_internal(&table) {
                statements.push(sql);
            }
        }
        Ok(statements)
    }

    /// A fingerprint of the layout of `tables` (and their indexes), which changes when the
    /// layout does. Tables that don't exist count as empty.
    pub fn schema_hash(&self, tables: &[String]) -> Result<String, StoreError> {
        let db = self.reader();
        let mut stmt = db.conn.prepare_cached(
            "SELECT type, name, coalesce(sql, '') FROM sqlite_schema
             WHERE lower(tbl_name) = lower(?1) ORDER BY type, name",
        )?;
        let mut sorted: Vec<&String> = tables.iter().collect();
        sorted.sort();
        let mut text = String::new();
        for table in sorted {
            let mut rows = stmt.query([table])?;
            while let Some(row) = rows.next()? {
                for i in 0..3 {
                    text.push_str(&row.get::<_, String>(i)?);
                    text.push('\n');
                }
            }
            text.push('\u{0}');
        }
        Ok(fingerprint(&text))
    }

    /// SQLite's counter of schema changes.
    pub fn schema_version(&self) -> Result<i64, StoreError> {
        let db = self.reader();
        Ok(db
            .conn
            .query_row("PRAGMA schema_version", [], |r| r.get(0))?)
    }
}

/// A fingerprint of every row of the owned tables that isn't the stranger's.
fn others(
    conn: &Connection,
    owned: &[(String, String)],
    stranger: &rusqlite::types::Value,
) -> Result<String, String> {
    let mut text = String::new();
    for (table, column) in owned {
        // Asked outright: SQLite reads an unknown name in double quotes as a piece of text,
        // and the comparison below would then pass for every row.
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2 COLLATE NOCASE)",
                [table, column],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !exists {
            return Err(format!(
                "{table} should say whose each row is in a column {column}, and has none"
            ));
        }
        let sql = format!(
            "SELECT * FROM {} WHERE {} IS NOT ?1 ORDER BY rowid",
            quote(table),
            quote(column)
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| {
            format!("{table} should say whose each row is in a column {column}: {e}")
        })?;
        let width = stmt.column_count();
        let mut rows = stmt.query([stranger]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            for i in 0..width {
                let value = row.get_ref(i).map_err(|e| e.to_string())?;
                text.push_str(&from_sql(value, None).to_string());
                text.push('\u{1}');
            }
            text.push('\n');
        }
        text.push('\u{0}');
    }
    Ok(fingerprint(&text))
}

/// A name as SQL takes any name: in double quotes.
fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn run_steps(
    conn: &Connection,
    steps: &[Step],
    params: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, StoreError> {
    let mut results = BTreeMap::new();
    // What earlier single-row steps found, for later ones to bind.
    let mut found: BTreeMap<String, Value> = BTreeMap::new();
    for step in steps {
        // A called statement waits for a script to ask.
        if step.run == Run::Called {
            continue;
        }
        let result = match &step.script {
            Some(source) => run_script(conn, steps, step, source, params)?,
            None => {
                let value_of = |name: &str| params.get(name).or_else(|| found.get(name)).cloned();
                let (result, row) = run_one(conn, step, &value_of)?;
                found.extend(row);
                result
            }
        };
        results.insert(step.name.clone(), result);
    }
    Ok(results)
}

/// Runs a script step. The statements it calls run on the same connection, inside the same
/// transaction, with the values it gives them and the caller the gateway vouches for.
fn run_script(
    conn: &Connection,
    steps: &[Step],
    step: &Step,
    source: &str,
    params: &BTreeMap<String, Value>,
) -> Result<Value, StoreError> {
    let input: Map<String, Value> = params
        .iter()
        .filter(|(name, _)| !name.starts_with(AUTH_PREFIX))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let auth = serde_json::json!({ "user": params.get(AUTH_USER), "role": params.get(AUTH_ROLE) });
    // What really went wrong in a statement, which the script only hears about.
    let mut went_wrong: Option<StoreError> = None;
    let outcome = {
        let mut call = |name: &str, given: Map<String, Value>| -> Result<Value, String> {
            let Some(called) = steps
                .iter()
                .find(|s| s.name == name && s.run == Run::Called && s.script.is_none())
            else {
                return Err(format!("no statement called {name} is marked `run: called`"));
            };
            if let Some(name) = given.keys().find(|name| name.starts_with(AUTH_PREFIX)) {
                return Err(format!("{name} is the gateway's to say, not the script's"));
            }
            let value_of = |name: &str| match name.starts_with(AUTH_PREFIX) {
                true => params.get(name).cloned(),
                false => given.get(name).cloned(),
            };
            match run_one(conn, called, &value_of) {
                Ok((result, _)) => Ok(result),
                Err(e) => {
                    let said = e.to_string();
                    went_wrong = Some(e);
                    Err(said)
                }
            }
        };
        script::run(source, &Value::Object(input), &auth, &mut call)
    };
    outcome.map_err(|e| match e {
        ScriptError::Refused { status, code, message } => {
            StoreError::Refused { status, code, message }
        }
        ScriptError::Statement => went_wrong.unwrap_or_else(|| {
            StoreError::Failed(format!("step {}: a statement failed", step.name))
        }),
        ScriptError::Broken(m) => StoreError::Failed(format!("step {}: {m}", step.name)),
    })
}

/// Runs one statement. Gives its result, and for a single row its values under the names
/// later steps bind them by: `{step}_{column}`.
fn run_one(
    conn: &Connection,
    step: &Step,
    value_of: &dyn Fn(&str) -> Option<Value>,
) -> Result<(Value, Vec<(String, Value)>), StoreError> {
    let mut stmt = conn.prepare_cached(&step.sql)?;
    for i in 1..=stmt.parameter_count() {
        let name = stmt
            .parameter_name(i)
            .map(|n| n[1..].to_string())
            .unwrap_or_default();
        let value = value_of(&name).ok_or_else(|| {
            StoreError::Failed(format!("step {} binds :{name}, which has no value", step.name))
        })?;
        stmt.raw_bind_parameter(i, to_sql(&value))?;
    }
    let columns: Vec<String> = stmt.column_names().map(|c| c.to_string()).collect();
    let mut out = Vec::new();
    let mut rows = stmt.raw_query();
    while let Some(row) = rows.next()? {
        if step.expect == Expect::None {
            continue;
        }
        let mut object = Map::new();
        for (i, column) in columns.iter().enumerate() {
            let value = from_sql(row.get_ref(i)?, step.columns.get(column).copied());
            object.insert(column.clone(), value);
        }
        out.push(Value::Object(object));
    }
    Ok(match step.expect {
        Expect::None => (Value::Null, Vec::new()),
        Expect::Many => (Value::Array(out), Vec::new()),
        Expect::One | Expect::Optional => {
            if out.len() > 1 {
                return Err(StoreError::Failed(format!(
                    "step {} expects one row and got {}",
                    step.name,
                    out.len()
                )));
            }
            let row = out.pop();
            if row.is_none() && step.expect == Expect::One {
                return Err(StoreError::NotFound {
                    step: step.name.clone(),
                });
            }
            let found = columns
                .iter()
                .map(|column| {
                    let value = row.as_ref().map_or(Value::Null, |r| r[column].clone());
                    (format!("{}_{column}", step.name), value)
                })
                .collect();
            (row.unwrap_or(Value::Null), found)
        }
    })
}

fn to_sql(value: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as Sql;
    match value {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(*b as i64),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Sql::Integer(i),
            None => Sql::Real(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => Sql::Text(s.clone()),
        other => Sql::Text(other.to_string()),
    }
}

fn from_sql(value: ValueRef<'_>, as_type: Option<ColumnType>) -> Value {
    let plain = match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(b.iter().map(|x| format!("{x:02x}")).collect()),
    };
    match (as_type, &plain) {
        (Some(ColumnType::Boolean), Value::Number(n)) => Value::Bool(n.as_f64() != Some(0.0)),
        (Some(ColumnType::Json), Value::String(s)) => {
            serde_json::from_str(s).unwrap_or(plain)
        }
        _ => plain,
    }
}

/// Refuses SQL that holds more than one statement. Text inside quotes and comments isn't code.
fn single_statement(sql: &str) -> Result<(), String> {
    let mut chars = sql.chars().peekable();
    let mut ended = false;
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' | '`' => {
                // A doubled quote inside is an escaped one, which reads as two strings here.
                for d in chars.by_ref() {
                    if d == c {
                        break;
                    }
                }
            }
            '[' => {
                for d in chars.by_ref() {
                    if d == ']' {
                        break;
                    }
                }
            }
            '-' if chars.peek() == Some(&'-') => {
                for d in chars.by_ref() {
                    if d == '\n' {
                        break;
                    }
                }
                continue;
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for d in chars.by_ref() {
                    if last == '*' && d == '/' {
                        break;
                    }
                    last = d;
                }
                continue;
            }
            ';' => {
                ended = true;
                continue;
            }
            c if c.is_whitespace() => continue,
            _ => {}
        }
        if ended {
            return Err("more than one SQL statement".into());
        }
    }
    Ok(())
}

/// A stable 64-bit FNV-1a hash, as hex. Not for security; only to notice changes.
pub fn fingerprint(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A database laid out as TUD would leave it: user tables with primary keys, and one of
    /// TUD's own tables.
    pub(crate) fn database(dir: &Path) -> PathBuf {
        let path = dir.join("app.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE todos (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 title TEXT NOT NULL,
                 done INTEGER NOT NULL DEFAULT 0,
                 owner_id INTEGER NOT NULL);
             CREATE TABLE _tud_meta (key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO _tud_meta VALUES ('name', 'test');
             INSERT INTO todos (title, owner_id) VALUES ('buy milk', 7), ('walk the dog', 8);",
        )
        .unwrap();
        path
    }

    fn step(sql: &str, expect: Expect) -> Step {
        Step {
            name: "row".into(),
            sql: sql.into(),
            script: None,
            run: Run::Turn,
            expect,
            columns: BTreeMap::new(),
        }
    }

    fn params(value: Value) -> BTreeMap<String, Value> {
        value
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    #[test]
    fn runs_a_bound_statement() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let steps = [step(
            "SELECT id, title FROM todos WHERE owner_id = :auth_user",
            Expect::Many,
        )];
        let out = store
            .execute(&steps, &params(json!({"auth_user": 7})), true)
            .unwrap();
        assert_eq!(out["row"], json!([{"id": 1, "title": "buy milk"}]));
    }

    #[test]
    fn a_value_is_never_sql() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let steps = [step(
            "SELECT id FROM todos WHERE title = :title",
            Expect::Many,
        )];
        let out = store
            .execute(&steps, &params(json!({"title": "x' OR '1'='1"})), true)
            .unwrap();
        assert_eq!(out["row"], json!([]));
    }

    #[test]
    fn the_guard_keeps_contracts_off_internals_and_the_schema() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        for sql in [
            "SELECT * FROM _tud_meta",
            "DELETE FROM _tud_meta",
            "SELECT name FROM sqlite_schema",
            "DROP TABLE todos",
            "CREATE TABLE x (id INTEGER PRIMARY KEY)",
            "ALTER TABLE todos ADD COLUMN x",
            "PRAGMA journal_mode = DELETE",
            "ATTACH 'other.sqlite' AS other",
            "COMMIT",
        ] {
            let denied = store.check(&[step(sql, Expect::Many)]);
            assert!(
                matches!(denied, Err(StoreError::Denied(_))),
                "{sql}: {denied:?}"
            );
        }
        // The same reach through a subquery is refused too.
        let sneaky = step(
            "SELECT id FROM todos WHERE title IN (SELECT value FROM _tud_meta)",
            Expect::Many,
        );
        assert!(matches!(
            store.check(&[sneaky]),
            Err(StoreError::Denied(_))
        ));
        // And the guard is off again for TLB itself.
        assert!(store.schema_hash(&["todos".into()]).is_ok());
    }

    #[test]
    fn check_reports_parameters_and_columns() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let info = store
            .check(&[step(
                "UPDATE todos SET done = :done WHERE id = :id RETURNING id, done",
                Expect::One,
            )])
            .unwrap();
        assert_eq!(info[0].params, ["done", "id"]);
        assert!(!info[0].read_only);
        assert_eq!(info[0].columns, ["id", "done"]);
        assert!(info[0].booleans.is_empty());
        assert!(store.check(&[step("SELECT ?1", Expect::Many)]).is_err());
        assert!(
            store
                .check(&[step("SELECT 1; DELETE FROM todos", Expect::Many)])
                .is_err()
        );
        assert!(store.check(&[step("SELECT ';' ; ", Expect::Many)]).is_ok());
    }

    #[test]
    fn check_finds_columns_declared_boolean() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(dir.path());
        Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE todos ADD COLUMN urgent BOOLEAN NOT NULL DEFAULT 0")
            .unwrap();
        let store = SqliteStore::open(&path).unwrap();
        let info = store
            .check(&[
                step("SELECT id, urgent, done FROM todos", Expect::Many),
                step(
                    "UPDATE todos SET urgent = 1 WHERE id = :id RETURNING id, urgent",
                    Expect::One,
                ),
                step("SELECT urgent AS hurry, urgent + 0 AS sum FROM todos", Expect::Many),
            ])
            .unwrap();
        assert_eq!(info[0].booleans, ["urgent"]);
        assert_eq!(info[1].booleans, ["urgent"]);
        assert_eq!(info[2].booleans, ["hurry"]);
        assert_eq!(info[0].plain, ["id", "urgent", "done"]);
        assert_eq!(info[2].plain, ["hurry"]);
    }

    #[test]
    fn check_reports_what_a_statement_reaches_for() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let info = store
            .check(&[
                step("SELECT title FROM todos WHERE owner_id = :auth_user", Expect::Many),
                step("UPDATE todos SET done = 1 WHERE id = :id RETURNING title", Expect::One),
                step("DELETE FROM todos WHERE id = :id", Expect::None),
                step("SELECT 1 AS one", Expect::One),
            ])
            .unwrap();
        let pairs = |set: &BTreeSet<(String, String)>| -> Vec<String> {
            set.iter().map(|(t, c)| format!("{t}.{c}")).collect()
        };
        assert_eq!(pairs(&info[0].reads), ["todos.owner_id", "todos.title"]);
        assert!(info[0].writes.is_empty());
        assert_eq!(pairs(&info[1].updates), ["todos.done"]);
        assert_eq!(pairs(&info[1].reads), ["todos.id", "todos.title"]);
        assert!(info[2].writes.contains("todos"));
        assert!(info[3].tables().is_empty());
        assert_eq!(info[0].tables().into_iter().collect::<Vec<_>>(), ["todos"]);
    }

    #[test]
    fn the_stranger_test_tells_scoped_plans_from_leaky_ones() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let owned = [("todos".to_string(), "owner_id".to_string())];
        let stranger = json!("someone-else");
        let test = |sql: &str, expect: Expect, extra: Value| {
            let mut p = params(extra);
            p.insert("auth_user".into(), stranger.clone());
            store.stranger_test(&[step(sql, expect)], &p, &owned, &stranger)
        };
        let leak = "depends on rows they don't own";
        let harm = "changes rows they don't own";

        // Reads: a list, a single row and a total, each with and without the filter.
        assert_eq!(test("SELECT id, title FROM todos WHERE owner_id = :auth_user", Expect::Many, json!({})), Ok(()));
        assert!(test("SELECT id, title FROM todos", Expect::Many, json!({})).unwrap_err().contains(leak));
        assert_eq!(test("SELECT title FROM todos WHERE id = :id AND owner_id = :auth_user", Expect::One, json!({"id": 1})), Ok(()));
        assert!(test("SELECT title FROM todos WHERE id = :id", Expect::One, json!({"id": 1})).unwrap_err().contains(leak));
        assert_eq!(test("SELECT count(*) AS n FROM todos WHERE owner_id = :auth_user", Expect::One, json!({})), Ok(()));
        assert!(test("SELECT count(*) AS n FROM todos", Expect::One, json!({})).unwrap_err().contains(leak));

        // Writes.
        assert_eq!(test("UPDATE todos SET done = 1 WHERE id = :id AND owner_id = :auth_user RETURNING id", Expect::One, json!({"id": 1})), Ok(()));
        assert!(test("UPDATE todos SET done = 1 WHERE id = :id RETURNING id", Expect::One, json!({"id": 1})).unwrap_err().contains(harm));
        assert!(test("DELETE FROM todos WHERE id = :id", Expect::None, json!({"id": 2})).unwrap_err().contains(harm));
        assert_eq!(test("INSERT INTO todos (title, owner_id) VALUES (:title, :auth_user) RETURNING title", Expect::One, json!({"title": "x"})), Ok(()));
        // A row made for someone else is a row the caller doesn't own.
        assert!(test("INSERT INTO todos (title, owner_id) VALUES (:title, 7) RETURNING title", Expect::One, json!({"title": "x"})).unwrap_err().contains(harm));

        // Nothing of all that was kept.
        let all = store
            .execute(&[step("SELECT id, done FROM todos ORDER BY id", Expect::Many)], &BTreeMap::new(), true)
            .unwrap();
        assert_eq!(all["row"], json!([{"id": 1, "done": 0}, {"id": 2, "done": 0}]));

        // A table that doesn't say whose its rows are can't be checked.
        let wrong = [("todos".to_string(), "author".to_string())];
        let p = params(json!({"auth_user": "x"}));
        let e = store.stranger_test(&[step("SELECT 1 AS n", Expect::One)], &p, &wrong, &stranger);
        assert!(e.unwrap_err().contains("should say whose"));
    }

    #[test]
    fn a_dry_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let gone = store
            .dry_run(&[step("DELETE FROM todos RETURNING id", Expect::Many)], &BTreeMap::new())
            .unwrap();
        assert_eq!(gone["row"].as_array().unwrap().len(), 2);
        let left = store
            .execute(&[step("SELECT count(*) AS n FROM todos", Expect::One)], &BTreeMap::new(), true)
            .unwrap();
        assert_eq!(left["row"], json!({"n": 2}));
    }

    #[test]
    fn steps_share_one_transaction_and_pass_values_on() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let mut first = step(
            "INSERT INTO todos (title, owner_id) VALUES (:title, :auth_user) RETURNING id",
            Expect::One,
        );
        first.name = "new".into();
        let mut second = step("SELECT title, done FROM todos WHERE id = :new_id", Expect::One);
        second.columns.insert("done".into(), ColumnType::Boolean);
        let p = params(json!({"title": "read", "auth_user": 7}));
        let out = store.execute(&[first.clone(), second], &p, false).unwrap();
        assert_eq!(out["row"], json!({"title": "read", "done": false}));

        // A later step that fails undoes the earlier one.
        let missing = step("SELECT id FROM todos WHERE id = -1", Expect::One);
        let failed = store.execute(&[first, missing], &p, false);
        assert!(matches!(failed, Err(StoreError::NotFound { .. })));
        let count = store
            .execute(
                &[step("SELECT count(*) AS n FROM todos", Expect::One)],
                &BTreeMap::new(),
                true,
            )
            .unwrap();
        assert_eq!(count["row"], json!({"n": 3}));
    }

    #[test]
    fn a_read_only_connection_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&database(dir.path())).unwrap();
        let out = store.execute(
            &[step("DELETE FROM todos", Expect::None)],
            &BTreeMap::new(),
            true,
        );
        assert!(out.is_err());
    }

    #[test]
    fn the_schema_hash_follows_the_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(dir.path());
        let store = SqliteStore::open(&path).unwrap();
        let tables = ["todos".to_string()];
        let before = store.schema_hash(&tables).unwrap();
        let version = store.schema_version().unwrap();
        assert_eq!(before, store.schema_hash(&tables).unwrap());
        // Something else (TUD) changes the layout.
        Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE todos ADD COLUMN due TEXT")
            .unwrap();
        assert_ne!(before, store.schema_hash(&tables).unwrap());
        assert_ne!(version, store.schema_version().unwrap());
    }
}
