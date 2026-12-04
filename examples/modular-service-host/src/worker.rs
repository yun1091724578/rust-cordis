//! T3 `compute@1` subprocess worker speaking `cordis-process/1`.

use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::Mutex;

fn write_frame(out: &Mutex<io::Stdout>, frame: &Value) {
    let mut line = serde_json::to_string(frame).expect("serialize frame");
    line.push('\n');
    let mut guard = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = guard.write_all(line.as_bytes());
    let _ = guard.flush();
}

fn main() {
    let out = Mutex::new(io::stdout());
    write_frame(
        &out,
        &json!({
            "type": "hello",
            "proto": "cordis-process/1",
            "worker_version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "capabilities": ["transform", "crash"]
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
                let args = frame.get("args").cloned().unwrap_or(Value::Null);
                match method {
                    "transform" => {
                        let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
                        let transformed = text.to_ascii_uppercase();
                        let len = transformed.len();
                        write_frame(
                            &out,
                            &json!({
                                "type": "res",
                                "id": id,
                                "ok": {
                                    "transformed": transformed,
                                    "len": len
                                }
                            }),
                        );
                    }
                    "crash" => {
                        std::process::exit(42);
                    }
                    other => {
                        write_frame(
                            &out,
                            &json!({
                                "type": "res",
                                "id": id,
                                "err": {
                                    "code": "compute.bad_request",
                                    "category": "business",
                                    "certainty": "reported",
                                    "retry": "never",
                                    "message": format!("unknown compute method `{other}`")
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
