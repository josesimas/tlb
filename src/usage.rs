//! Which contracts are called, how often and how fast: one line of JSON per call in
//! `tlb/usage.jsonl`. It shows the contracts nobody calls any more, and where the time goes.
//! Only the route is kept, never what was sent or answered.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct Call {
    /// Seconds since 1970.
    pub at: i64,
    /// The id of the contract that answered, if one did.
    #[serde(default)]
    pub contract: Option<String>,
    /// Its version and revision at the time: `todos.list@1.2`.
    #[serde(default)]
    pub label: Option<String>,
    pub method: String,
    /// The contract's path template, or the path asked for when no contract answers it.
    pub route: String,
    pub status: u16,
    pub ms: f64,
    /// Whether this call asked the compiler for something, whatever came of it.
    #[serde(default)]
    pub compiled: bool,
}

pub struct Usage {
    file: Mutex<File>,
}

impl Usage {
    pub fn open(file: &Path) -> std::io::Result<Usage> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = File::options().create(true).append(true).open(file)?;
        Ok(Usage {
            file: Mutex::new(file),
        })
    }

    /// Adds a call. A log that can't be written is not a reason to fail the call.
    pub fn record(&self, call: &Call) {
        if let Ok(mut line) = serde_json::to_string(call) {
            line.push('\n');
            let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
            let _ = file.write_all(line.as_bytes());
        }
    }
}

pub fn ms(elapsed: Duration) -> f64 {
    (elapsed.as_secs_f64() * 100_000.0).round() / 100.0
}

/// What the log says about one contract.
#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub calls: u64,
    /// Calls answered with a server error, which are the endpoint's fault.
    pub failures: u64,
    /// Calls refused as the client's fault: bad input, not signed in, nothing found.
    pub refusals: u64,
    /// Over the calls that were served without the compiler. None if there were none.
    pub mean_ms: Option<f64>,
    pub max_ms: f64,
    pub last_at: i64,
}

/// The log, summed up per contract. Calls no contract answered are under the empty name.
/// Compilations are left out of the timings: they measure the model, not the endpoint.
pub fn summarize(file: &Path) -> std::io::Result<BTreeMap<String, Summary>> {
    let mut all: BTreeMap<String, Summary> = BTreeMap::new();
    let mut timed: BTreeMap<String, (f64, u64)> = BTreeMap::new();
    for line in BufReader::new(File::open(file)?).lines() {
        // A line cut short by a crash is skipped.
        let Ok(call) = serde_json::from_str::<Call>(&line?) else {
            continue;
        };
        let name = call.contract.unwrap_or_default();
        let s = all.entry(name.clone()).or_default();
        s.calls += 1;
        match call.status {
            500.. => s.failures += 1,
            400..=499 => s.refusals += 1,
            _ => {}
        }
        s.last_at = s.last_at.max(call.at);
        if !call.compiled {
            s.max_ms = s.max_ms.max(call.ms);
            let (sum, n) = timed.entry(name).or_default();
            *sum += call.ms;
            *n += 1;
        }
    }
    for (name, (sum, n)) in timed {
        if let Some(s) = all.get_mut(&name) {
            s.mean_ms = Some(sum / n as f64);
        }
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_up_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tlb").join("usage.jsonl");
        let usage = Usage::open(&file).unwrap();
        let call = |contract: Option<&str>, status: u16, ms: f64, compiled: bool, at: i64| Call {
            at,
            contract: contract.map(String::from),
            label: contract.map(|c| format!("{c}@1")),
            method: "GET".into(),
            route: "/todos".into(),
            status,
            ms,
            compiled,
        };
        usage.record(&call(Some("todos.list"), 200, 5000.0, true, 10));
        usage.record(&call(Some("todos.list"), 200, 2.0, false, 20));
        usage.record(&call(Some("todos.list"), 422, 4.0, false, 30));
        usage.record(&call(Some("todos.list"), 500, 6.0, false, 25));
        usage.record(&call(None, 404, 1.0, false, 40));
        std::fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(b"{\"at\": 1, \"cut sh").unwrap();

        let all = summarize(&file).unwrap();
        assert_eq!(
            all["todos.list"],
            Summary { calls: 4, failures: 1, refusals: 1, mean_ms: Some(4.0), max_ms: 6.0, last_at: 30 }
        );
        assert_eq!(all[""].calls, 1);
        assert_eq!(ms(Duration::from_micros(1234)), 1.23);
    }
}
