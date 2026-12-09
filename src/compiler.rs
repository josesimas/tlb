//! Whoever turns a brief about one endpoint into a plan. In practice TUD, over HTTP; TLB never
//! calls a model itself. docs/DESIGN.md, sections 7.3 and 7.5.

use std::fmt;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::contract::{Input, Output, Step, Tables};

/// A compilation waits on a model, which takes seconds and sometimes much longer.
const TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub enum CompileError {
    /// The compiler couldn't be reached, or refused the caller.
    Unavailable(String),
    /// It was reached and failed.
    Failed(String),
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompileError::Unavailable(m) | CompileError::Failed(m) => write!(f, "{m}"),
        }
    }
}

/// What a compilation gives: a plan, or the reason there isn't one.
#[derive(Debug, Clone)]
pub enum Prepared {
    Plan(Plan),
    Refuse(Refusal),
}

/// The parts of a contract that the compiler decides.
#[derive(Debug, Clone, Deserialize)]
pub struct Plan {
    pub steps: Vec<Step>,
    #[serde(default)]
    pub input: Input,
    #[serde(default)]
    pub output: Output,
    #[serde(default)]
    pub tables: Tables,
    /// The operation in the compiler's history, which undoing reverts.
    pub op_id: i64,
    /// The schema changes that operation made.
    #[serde(default)]
    pub ddl: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Refusal {
    /// `ambiguous`, `duplicate` or `unsupported`.
    pub reason: String,
    #[serde(default)]
    pub message: String,
    /// The table that already holds what was asked for.
    #[serde(default)]
    pub same_as: Option<String>,
}

pub trait Compiler: Send + Sync {
    fn prepare(&self, brief: &Value) -> Result<Prepared, CompileError>;
    /// Reverts a compilation's schema change. Only safe while nothing has been written since.
    fn undo(&self, op_id: i64) -> Result<(), CompileError>;
}

/// Reads a `prepare` answer.
pub fn parse(answer: Value) -> Result<Prepared, CompileError> {
    let bad = |e: serde_json::Error| CompileError::Failed(format!("the compiler's answer isn't a plan: {e}"));
    match answer["outcome"].as_str() {
        Some("plan") => serde_json::from_value(answer).map(Prepared::Plan).map_err(bad),
        Some("refuse") => serde_json::from_value(answer).map(Prepared::Refuse).map_err(bad),
        _ => Err(CompileError::Failed(
            "the compiler's answer has no outcome".into(),
        )),
    }
}

/// `tud serve`, reached over HTTP.
pub struct HttpTud {
    url: String,
    token: String,
    agent: ureq::Agent,
}

impl HttpTud {
    pub fn new(url: &str, token: &str) -> HttpTud {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            // A failure carries a JSON body worth reading.
            .http_status_as_error(false)
            .build()
            .into();
        HttpTud {
            url: url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            agent,
        }
    }

    fn post(&self, command: &str, args: &Value) -> Result<Value, CompileError> {
        let url = format!("{}/{command}", self.url);
        let mut response = self
            .agent
            .post(&url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .send_json(args)
            .map_err(|e| CompileError::Unavailable(format!("can't reach TUD at {}: {e}", self.url)))?;
        let status = response.status().as_u16();
        let body: Value = response
            .body_mut()
            .read_json()
            .map_err(|e| CompileError::Failed(format!("TUD's answer isn't JSON: {e}")))?;
        match status {
            200..=299 => Ok(body),
            401 | 403 => Err(CompileError::Unavailable(
                "TUD refused the token (set --tud-token or TUD_TOKEN)".into(),
            )),
            _ => Err(CompileError::Failed(format!(
                "TUD answered {status}: {}",
                body["error"].as_str().unwrap_or("no reason given")
            ))),
        }
    }

    /// Whether TUD answers, and for which database.
    pub fn status(&self) -> Result<Value, CompileError> {
        let url = format!("{}/status", self.url);
        let mut response = self
            .agent
            .get(&url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .call()
            .map_err(|e| CompileError::Unavailable(format!("can't reach TUD at {}: {e}", self.url)))?;
        if response.status().as_u16() == 401 {
            return Err(CompileError::Unavailable(
                "TUD refused the token (set --tud-token or TUD_TOKEN)".into(),
            ));
        }
        response
            .body_mut()
            .read_json()
            .map_err(|e| CompileError::Failed(format!("TUD's answer isn't JSON: {e}")))
    }
}

impl Compiler for HttpTud {
    fn prepare(&self, brief: &Value) -> Result<Prepared, CompileError> {
        parse(self.post("prepare", brief)?)
    }

    fn undo(&self, op_id: i64) -> Result<(), CompileError> {
        self.post("undo", &json!({ "id": op_id, "cascade": true }))
            .map(|_| ())
    }
}
