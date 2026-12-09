//! A contract as it is written in a file: what one endpoint accepts, the SQL it runs and what
//! it answers. docs/DESIGN.md, section 5.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The parameter that carries the authenticated caller. Client input can never set it.
pub const AUTH_USER: &str = "auth_user";
/// The parameter that carries the caller's role, or NULL.
pub const AUTH_ROLE: &str = "auth_role";
/// Names with this prefix belong to the gateway, not to the client.
pub const AUTH_PREFIX: &str = "auth_";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Contract {
    pub id: String,
    /// Changes on purpose when the contract stops fitting the callers it had.
    #[serde(default = "one")]
    pub version: u32,
    /// Counts the times the contract was extended without breaking them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub revision: u32,
    #[serde(default)]
    pub state: State,
    #[serde(rename = "match")]
    pub route: Route,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default)]
    pub input: Input,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub output: Output,
    #[serde(default)]
    pub tables: Tables,
    /// Where the contract came from, and each time it was extended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Value>,
}

fn one() -> u32 {
    1
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Contract {
    /// How the contract names itself in the `TLB-Contract` header.
    pub fn label(&self) -> String {
        match self.revision {
            0 => format!("{}@{}", self.id, self.version),
            r => format!("{}@{}.{r}", self.id, self.version),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Draft,
    #[default]
    Active,
    Stale,
    Frozen,
    Deprecated,
}

impl State {
    /// Whether requests are answered by a contract in this state.
    pub fn served(self) -> bool {
        matches!(self, State::Active | State::Frozen | State::Deprecated)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub method: String,
    /// A path template: `/todos/{id}`.
    pub path: String,
}

/// Who may call: `public`, `user` (anyone signed in) or `role:<name>`. A contract that doesn't
/// say needs a signed-in caller.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub enum Auth {
    Public,
    #[default]
    User,
    Role(String),
}

impl TryFrom<String> for Auth {
    type Error = String;

    fn try_from(s: String) -> Result<Auth, String> {
        Ok(match s.as_str() {
            "public" => Auth::Public,
            "user" => Auth::User,
            other => match other.strip_prefix("role:") {
                Some(role) if !role.is_empty() => Auth::Role(role.to_string()),
                _ => return Err(format!("{s:?} isn't public, user or role:<name>")),
            },
        })
    }
}

impl From<Auth> for String {
    fn from(auth: Auth) -> String {
        match auth {
            Auth::Public => "public".into(),
            Auth::User => "user".into(),
            Auth::Role(role) => format!("role:{role}"),
        }
    }
}

/// JSON Schemas for the three places input comes from. Each must describe an object whose
/// properties are the parameters. A part with no schema accepts nothing.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub name: String,
    /// One SQL statement with named parameters (`:title`). A step has this or `script`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sql: String,
    /// The body of a JavaScript function, for what SQL is awkward at. It gets `input`, `auth`,
    /// `db.run(step, values)` for the statements of this contract marked `run: called`, and
    /// `fail(status, code, message)`; what it returns is the step's result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// When a statement runs: in its turn, or only when a script calls it.
    #[serde(default, skip_serializing_if = "Run::is_in_turn")]
    pub run: Run,
    #[serde(default)]
    pub expect: Expect,
    /// How to present columns SQLite has no type for: `done: boolean`, `tags: json`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub columns: BTreeMap<String, ColumnType>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Run {
    /// With the other steps, in order.
    #[default]
    Turn,
    /// Only when a script asks for it with `db.run`, with the values the script gives.
    Called,
}

impl Run {
    fn is_in_turn(&self) -> bool {
        *self == Run::Turn
    }
}

/// How many rows a step should give, and so the shape of its result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Expect {
    /// Exactly one row, as an object. None is a 404.
    One,
    /// One row as an object, or null.
    Optional,
    /// Any number of rows, as an array.
    #[default]
    Many,
    /// Rows are not looked at; the result is null.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ColumnType {
    Boolean,
    Json,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    #[serde(default = "ok")]
    pub status: u16,
    /// The response body. A string `$step` stands for that step's result and `$step.column`
    /// for one value of a single-row step; `$$` starts a literal dollar sign.
    #[serde(default)]
    pub body: Value,
}

fn ok() -> u16 {
    200
}

impl Default for Output {
    fn default() -> Self {
        Output {
            status: ok(),
            body: Value::Null,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tables {
    #[serde(default)]
    pub reads: Vec<String>,
    #[serde(default)]
    pub writes: Vec<String>,
    /// The fingerprint of the layout of those tables when the contract was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_hash: Option<String>,
}

impl Tables {
    pub fn all(&self) -> Vec<String> {
        let mut all: Vec<String> = self.reads.iter().chain(&self.writes).cloned().collect();
        all.sort();
        all.dedup();
        all
    }
}
