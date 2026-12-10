//! Sends a method's requests with goose and measures the answers.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use goose::config::GooseConfiguration;
use goose::metrics::GooseMetrics;
use goose::prelude::*;
use goose::test_plan::TestPlanStepAction;
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;

use super::RPC_PATH;

/// One phase of a method: its clients send requests back to back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Phase {
    pub requests: usize,
    /// Requests without a JSON-RPC result, including HTTP errors and
    /// timeouts.
    pub errors: usize,
    /// Requests with a result, per second.
    pub requests_per_s: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
}

/// `clients` clients send `bodies` in turn for `seconds`, starting with the
/// first, each waiting for its answer before sending the next.
pub fn measure(
    runtime: &Runtime,
    base_url: &str,
    bodies: Arc<[String]>,
    clients: usize,
    seconds: u64,
) -> Result<Phase> {
    let clients_arg = clients.to_string();
    let run_time = format!("{seconds}s");
    let args = [
        "--host",
        base_url,
        "--users",
        &clients_arg,
        // Start all clients at once.
        "--increase-rate",
        &clients_arg,
        "--quiet",
        "--no-telnet",
        "--no-print-metrics",
        "--run-time",
        &run_time,
    ];
    let config = GooseConfiguration::parse_args_default(&args)?;

    let next = Arc::new(AtomicUsize::new(0));
    let send = Transaction::new(Arc::new(move |user: &mut GooseUser| {
        let body = bodies[next.fetch_add(1, Ordering::Relaxed) % bodies.len()].clone();
        Box::pin(async move { send(user, body).await })
    }));

    let mut metrics = runtime.block_on(
        GooseAttack::initialize_with_config(config)?
            .register_scenario(scenario!("rpc").register_transaction(send))
            .execute(),
    )?;
    let measured_s = measured_seconds(&metrics)?;
    let requests = std::mem::take(&mut metrics.requests)
        .into_values()
        .next()
        .context("no requests were sent")?;
    let times = &requests.raw_data;
    let ms = |percent| times.percentile_us(percent) as f64 / 1000.0;
    Ok(Phase {
        requests: times.counter,
        errors: requests.fail_count,
        requests_per_s: requests.success_count as f64 / measured_s,
        p50_ms: ms(0.5),
        p95_ms: ms(0.95),
        p99_ms: ms(0.99),
    })
}

/// How long all clients ran, which is the time the metrics cover. Goose's own
/// `duration` is rounded to whole seconds.
fn measured_seconds(metrics: &GooseMetrics) -> Result<f64> {
    let (start, end) = metrics
        .history
        .windows(2)
        .find(|steps| matches!(steps[0].action, TestPlanStepAction::Maintaining))
        .map(|steps| (steps[0].timestamp, steps[1].timestamp))
        .context("goose recorded no time with all clients running")?;
    Ok((end - start).num_milliseconds().max(1) as f64 / 1000.0)
}

/// Post one request. JSON-RPC errors come with status 200, so an answer
/// without a result is marked failed here.
async fn send(user: &mut GooseUser, body: String) -> TransactionResult {
    let request = user
        .get_request_builder(&GooseMethod::Post, RPC_PATH)?
        .header("content-type", "application/json")
        .body(body);
    let request = GooseRequest::builder().set_request_builder(request).build();
    let mut goose = user.request(request).await?;
    // Goose already counted transport errors and error statuses.
    let Ok(response) = goose.response else {
        return Ok(());
    };
    let reply = response.bytes().await.unwrap_or_default();
    if has_result(&reply) {
        Ok(())
    } else {
        let reply = String::from_utf8_lossy(&reply);
        user.set_failure("no result", &mut goose.request, None, Some(&reply))
    }
}

/// Whether a JSON-RPC reply has a result. Pathfinder puts `result` or `error`
/// right after `jsonrpc`, so the start of a reply is enough. Parsing every
/// reply would take CPU from the node under load.
fn has_result(reply: &[u8]) -> bool {
    if let Some(rest) = reply.strip_prefix(br#"{"jsonrpc":"2.0","#) {
        if rest.starts_with(br#""result""#) {
            return true;
        }
        if rest.starts_with(br#""error""#) {
            return false;
        }
    }
    serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(reply)
        .is_ok_and(|reply| reply.contains_key("result"))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use super::*;

    /// Answers each request with a result, or an error if its body says
    /// `fail`.
    fn fake_node() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut length = 0;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if line == "\r\n" {
                                break;
                            }
                            if let Some(value) = line.to_lowercase().strip_prefix("content-length:")
                            {
                                length = value.trim().parse().unwrap();
                            }
                        }
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).unwrap();
                        let reply = if String::from_utf8_lossy(&body).contains("fail") {
                            r#"{"jsonrpc":"2.0","error":{"code":1,"message":"no"},"id":1}"#
                        } else {
                            r#"{"jsonrpc":"2.0","result":"0x1","id":1}"#
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: \
                             {}\r\n\r\n{reply}",
                            reply.len()
                        );
                        stream.write_all(response.as_bytes()).unwrap();
                    }
                });
            }
        });
        url
    }

    #[test]
    fn counts_requests_without_a_result_as_errors() {
        let runtime = Runtime::new().unwrap();
        let url = fake_node();
        let bodies: Arc<[String]> = Arc::from(["ok".to_string(), "fail".to_string()]);

        // One client alternates between the two.
        let phase = measure(&runtime, &url, bodies.clone(), 1, 1).unwrap();
        assert!(phase.requests > 10);
        assert!(phase.errors.abs_diff(phase.requests / 2) <= 1, "{phase:?}");
        assert!(phase.p50_ms > 0.0 && phase.p50_ms <= phase.p99_ms);
        // Only answers with a result count, over the measured second.
        let successes = (phase.requests - phase.errors) as f64;
        assert!(
            (phase.requests_per_s / successes - 1.0).abs() < 0.2,
            "{phase:?}"
        );

        // Goose runs again in the same process.
        let phase = measure(&runtime, &url, bodies, 3, 1).unwrap();
        assert!(phase.requests > 10 && phase.errors > 0);
    }

    #[test]
    fn tells_results_from_errors() {
        assert!(has_result(br#"{"jsonrpc":"2.0","result":null,"id":1}"#));
        assert!(!has_result(
            br#"{"jsonrpc":"2.0","error":{"code":1},"id":1}"#
        ));
        // Other field orders and spacing are parsed.
        assert!(has_result(br#"{"id": 1, "jsonrpc": "2.0", "result": []}"#));
        assert!(!has_result(br#"{"id": 1, "error": {}}"#));
        assert!(!has_result(b""));
        assert!(!has_result(b"<html>"));
    }
}
