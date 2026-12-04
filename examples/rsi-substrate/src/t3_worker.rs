//! Shared T3 subprocess worker runtime (`cordis-process/1`) for the Phase 4 RSI closed loop.

use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::Mutex;
use std::time::Duration;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerVariant {
    V1Baseline,
    BadContract,
    RegressedCanary,
    SilentRegression,
    V3Improved,
}

impl WorkerVariant {
    pub fn label(self) -> &'static str {
        match self {
            Self::V1Baseline => "v1",
            Self::BadContract => "bad-contract",
            Self::RegressedCanary => "v2-regressed",
            Self::SilentRegression => "v2-silent-wrong",
            Self::V3Improved => "v3-improved",
        }
    }
}

fn write_frame(out: &Mutex<io::Stdout>, frame: &Value) {
    let mut line = serde_json::to_string(frame).expect("serialize frame");
    line.push('\n');
    let mut guard = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = guard.write_all(line.as_bytes());
    let _ = guard.flush();
}

fn eval_task(variant: WorkerVariant, input: &str) -> Result<String, String> {
    if let Some(rest) = input.strip_prefix("add:") {
        let mut parts = rest.splitn(2, ',');
        let a: i64 = parts
            .next()
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| format!("invalid add operand in `{input}`"))?;
        let b: i64 = parts
            .next()
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| format!("invalid add operand in `{input}`"))?;
        return Ok((a + b).to_string());
    }
    if let Some(rest) = input.strip_prefix("mul:") {
        let mut parts = rest.splitn(2, ',');
        let a: i64 = parts
            .next()
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| format!("invalid mul operand in `{input}`"))?;
        let b: i64 = parts
            .next()
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| format!("invalid mul operand in `{input}`"))?;
        return Ok((a * b).to_string());
    }
    if let Some(rest) = input.strip_prefix("upper:") {
        return Ok(rest.to_ascii_uppercase());
    }
    if let Some(rest) = input.strip_prefix("reverse:") {
        return Ok(rest.chars().rev().collect());
    }
    if let Some(rest) = input.strip_prefix("trim_upper:") {
        return match variant {
            // Baseline v1 intentionally forgets `.trim()` so staging eval scores 7/8
            // and leaves room for v3-improved to demonstrate genuine quality improvement.
            WorkerVariant::V1Baseline => Ok(rest.to_ascii_uppercase()),
            WorkerVariant::BadContract
            | WorkerVariant::RegressedCanary
            | WorkerVariant::SilentRegression
            | WorkerVariant::V3Improved => Ok(rest.trim().to_ascii_uppercase()),
        };
    }
    Err(format!("unsupported task input `{input}`"))
}

pub fn run_worker(variant: WorkerVariant) {
    let out = Mutex::new(io::stdout());
    write_frame(
        &out,
        &json!({
            "type": "hello",
            "proto": "cordis-process/1",
            "worker_version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "capabilities": ["solve"]
        }),
    );

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        if raw.trim().is_empty() {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        match frame.get("type").and_then(Value::as_str) {
            Some("ping") => {
                let seq = frame.get("seq").and_then(Value::as_u64).unwrap_or(0);
                write_frame(&out, &json!({ "type": "pong", "seq": seq }));
            }
            Some("configure") => {
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                write_frame(&out, &json!({ "type": "res", "id": id, "ok": true }));
            }
            Some("shutdown") => break,
            Some("req") => {
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
                if method != "solve" {
                    write_frame(
                        &out,
                        &json!({
                            "type": "res",
                            "id": id,
                            "err": {
                                "code": "solver.unknown_method",
                                "category": "protocol",
                                "certainty": "not_executed",
                                "retry": "never",
                                "message": format!("unknown method `{method}`")
                            }
                        }),
                    );
                    continue;
                }

                let args = frame.get("args").cloned().unwrap_or(Value::Null);
                let task_id = args.get("task_id").and_then(Value::as_u64).unwrap_or(0);
                let input = args.get("input").and_then(Value::as_str).unwrap_or("");
                let delay_ms = args
                    .get("delay_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(2_000);
                if delay_ms > 0 {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                }

                // Regressed canary passes golden staging (`task_id < 100`),
                // but fails on live canary edge traffic (`task_id >= 100 && input.contains("edge")`).
                if variant == WorkerVariant::RegressedCanary
                    && task_id >= 100
                    && input.contains("edge")
                {
                    write_frame(
                        &out,
                        &json!({
                            "type": "res",
                            "id": id,
                            "err": {
                                "code": "solver.canary_regression",
                                "category": "business",
                                "certainty": "reported",
                                "retry": "never",
                                "message": "regressed variant failed on live edge input"
                            }
                        }),
                    );
                    continue;
                }

                match eval_task(variant, input) {
                    Ok(answer) => {
                        let ok_payload = match variant {
                            // Omit required `confidence` field to trigger ProcessService's MethodIoSchema gate.
                            WorkerVariant::BadContract => json!({
                                "answer": answer,
                                "variant": variant.label(),
                            }),
                            WorkerVariant::V1Baseline => json!({
                                "answer": answer,
                                "confidence": 0.90,
                                "variant": variant.label(),
                            }),
                            WorkerVariant::RegressedCanary => json!({
                                "answer": answer,
                                "confidence": 0.95,
                                "variant": variant.label(),
                            }),
                            WorkerVariant::SilentRegression => {
                                // Passes staging (`task_id < 100`), but on live edge inputs
                                // returns a schema-valid `Ok` response with a silently wrong answer.
                                let delivered = if task_id >= 100 && input.contains("edge") {
                                    "CORRUPTED_OUTPUT".to_string()
                                } else {
                                    answer
                                };
                                json!({
                                    "answer": delivered,
                                    "confidence": 0.96,
                                    "variant": variant.label(),
                                })
                            }
                            WorkerVariant::V3Improved => json!({
                                "answer": answer,
                                "confidence": 0.99,
                                "variant": variant.label(),
                            }),
                        };
                        write_frame(
                            &out,
                            &json!({
                                "type": "res",
                                "id": id,
                                "ok": ok_payload,
                            }),
                        );
                    }
                    Err(msg) => {
                        write_frame(
                            &out,
                            &json!({
                                "type": "res",
                                "id": id,
                                "err": {
                                    "code": "solver.bad_input",
                                    "category": "business",
                                    "certainty": "reported",
                                    "retry": "never",
                                    "message": msg
                                }
                            }),
                        );
                    }
                }
            }
            _ => {}
        }
    }
}
