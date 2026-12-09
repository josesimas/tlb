//! Pre-warming: sends a file of sample requests to a running TLB, so that its endpoints are
//! compiled before a person is waiting for them. The file is in the `.http` format editors
//! use: requests separated by `###`, each a request line, headers, a blank line and a body.

use std::time::{Duration, Instant};

/// One request of the file.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub method: String,
    /// The path and query.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// The requests in a `.http` file.
pub fn parse(text: &str) -> Result<Vec<Sample>, String> {
    let mut samples = Vec::new();
    let mut block: Vec<&str> = Vec::new();
    let mut start = 1;
    for (number, line) in text.lines().chain(["###"]).enumerate() {
        if !line.starts_with("###") {
            block.push(line);
            continue;
        }
        if let Some(sample) = one(&block).map_err(|e| format!("line {start}: {e}"))? {
            samples.push(sample);
        }
        block.clear();
        start = number + 2;
    }
    Ok(samples)
}

fn one(block: &[&str]) -> Result<Option<Sample>, String> {
    let comment = |line: &str| line.starts_with('#') || line.starts_with("//");
    let mut lines = block.iter().copied().skip_while(|l| l.trim().is_empty() || comment(l));
    let Some(first) = lines.next() else {
        return Ok(None);
    };
    let mut words = first.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        return Err(format!("{first:?} isn't a request line like `GET /todos`"));
    };
    if !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(format!("{method:?} isn't a method"));
    }
    // A full address is taken for its path: where to send is the caller's to say.
    let target = match target.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => target,
    };
    if !target.starts_with('/') {
        return Err(format!("the path {target:?} must start with /"));
    }
    let mut headers = Vec::new();
    for line in lines.by_ref() {
        if line.trim().is_empty() {
            break;
        }
        if comment(line) {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!("{line:?} isn't a header"));
        };
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    let body: Vec<&str> = lines.collect();
    Ok(Some(Sample {
        method: method.to_string(),
        target: target.to_string(),
        headers,
        body: body.join("\n").trim().to_string(),
    }))
}

/// How one request went.
#[derive(Debug)]
pub struct Outcome {
    pub status: u16,
    /// The contract that answered, from the `TLB-Contract` header.
    pub contract: Option<String>,
    /// Whether this call compiled or extended it.
    pub compiled: bool,
    pub took: Duration,
    /// The error's message, if it was one.
    pub message: Option<String>,
}

/// Sends the samples in order to the TLB at `url`, with `extra` headers on each.
pub fn send(
    url: &str,
    samples: &[Sample],
    extra: &[(String, String)],
    mut each: impl FnMut(&Sample, &Result<Outcome, String>),
) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        // A compilation takes as long as the model does.
        .timeout_global(Some(Duration::from_secs(300)))
        .http_status_as_error(false)
        .build()
        .into();
    for sample in samples {
        let outcome = (|| {
            let mut request = ureq::http::Request::builder()
                .method(sample.method.as_str())
                .uri(format!("{}{}", url.trim_end_matches('/'), sample.target));
            let mut typed = false;
            for (name, value) in extra.iter().chain(&sample.headers) {
                typed |= name.eq_ignore_ascii_case("content-type");
                request = request.header(name.as_str(), value.as_str());
            }
            if !sample.body.is_empty() && !typed {
                request = request.header("content-type", "application/json");
            }
            let request = request.body(sample.body.clone()).map_err(|e| e.to_string())?;
            let started = Instant::now();
            let mut response = agent.run(request).map_err(|e| e.to_string())?;
            let took = started.elapsed();
            let header = |name: &str| {
                response.headers().get(name).and_then(|v| v.to_str().ok()).map(String::from)
            };
            let (contract, compiled) = (header("tlb-contract"), header("tlb-compiled").is_some());
            let status = response.status().as_u16();
            let message = if status >= 400 {
                let text = response.body_mut().read_to_string().unwrap_or_default();
                serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| v["error"]["message"].as_str().map(String::from))
            } else {
                None
            };
            Ok(Outcome { status, contract, compiled, took, message })
        })();
        each(sample, &outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_http_file() {
        let text = "# Todos\n\nPOST /todos\nTLB-Intent: add a todo\n\n{\"title\": \"buy milk\"}\n\n### list them\nGET http://localhost:7884/todos?done=true HTTP/1.1\n// who\nTLB-Dev-User: 7\n###\n\n###\nDELETE /todos/1\n";
        let samples = parse(text).unwrap();
        assert_eq!(samples.len(), 3);
        assert_eq!(
            samples[0],
            Sample {
                method: "POST".into(),
                target: "/todos".into(),
                headers: vec![("TLB-Intent".into(), "add a todo".into())],
                body: "{\"title\": \"buy milk\"}".into(),
            }
        );
        assert_eq!(samples[1].target, "/todos?done=true");
        assert_eq!(samples[1].headers, [("TLB-Dev-User".to_string(), "7".to_string())]);
        assert_eq!((samples[2].method.as_str(), samples[2].body.as_str()), ("DELETE", ""));

        assert!(parse("fetch /todos").unwrap_err().contains("line 1"));
        assert!(parse("GET /a\n###\nGET todos").unwrap_err().contains("line 3"));
        assert!(parse("GET /a\nno header here\n").is_err());
        assert!(parse("\n# nothing\n").unwrap().is_empty());
    }
}
