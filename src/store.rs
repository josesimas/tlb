//! TLB's own way into the SQLite file: one connection that writes, a few that only read, and a
//! guard on all of them. TUD is not involved. docs/DESIGN.md, section 7.4.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::{Map, Value};

use crate::contract::{ColumnType, Expect, Step};

/// How long a statement waits for another writer (TUD compiling, say) before giving up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const READERS: usize = 4;

#[derive(Debug)]
pub enum StoreError {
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
}

/// A connection and the switch of its guard. The guard is on while a contract's statements are
/// prepared and run, and off for TLB's own statements (BEGIN, COMMIT, reading the schema).
struct Guarded {
    conn: Connection,
    guard: Arc<AtomicBool>,
}

impl Guarded {
    fn open(path: &Path, flags: OpenFlags) -> Result<Guarded, StoreError> {
        let mut conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.set_prepared_statement_cache_capacity(256);
        let guard = Arc::new(AtomicBool::new(false));
        let on = guard.clone();
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if on.load(Ordering::SeqCst) {
                authorize(ctx.action)
            } else {
                Authorization::Allow
            }
        }))?;
        Ok(Guarded { conn, guard })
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
                single_statement(&step.sql)
                    .map_err(|m| StoreError::Failed(format!("step {}: {m}", step.name)))?;
                db.guarded(|conn| -> Result<StatementInfo, StoreError> {
                    let stmt = conn.prepare(&step.sql)?;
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

fn run_steps(
    conn: &Connection,
    steps: &[Step],
    params: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, StoreError> {
    let mut results = BTreeMap::new();
    // What earlier single-row steps found, for later ones to bind.
    let mut found: BTreeMap<String, Value> = BTreeMap::new();
    for step in steps {
        let mut stmt = conn.prepare_cached(&step.sql)?;
        for i in 1..=stmt.parameter_count() {
            let name = stmt
                .parameter_name(i)
                .map(|n| n[1..].to_string())
                .unwrap_or_default();
            let value = params.get(&name).or_else(|| found.get(&name)).ok_or_else(|| {
                StoreError::Failed(format!("step {} binds :{name}, which has no value", step.name))
            })?;
            stmt.raw_bind_parameter(i, to_sql(value))?;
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
        let result = match step.expect {
            Expect::None => Value::Null,
            Expect::Many => Value::Array(out),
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
                for column in &columns {
                    let value = row.as_ref().map_or(Value::Null, |r| r[column].clone());
                    found.insert(format!("{}_{column}", step.name), value);
                }
                row.unwrap_or(Value::Null)
            }
        };
        results.insert(step.name.clone(), result);
    }
    Ok(results)
}

/// A JSON value as SQLite stores it: true and false as 1 and 0, objects and arrays as JSON text.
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
