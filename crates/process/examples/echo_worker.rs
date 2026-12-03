//! Minimal zero-extra-dep Rust stdio worker speaking `cordis-process/1` for T3 contract tests.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn write_frame(out: &Mutex<io::Stdout>, frame: &Value) {
    let mut line = serde_json::to_string(frame).expect("serialize frame");
    line.push('\n');
    let mut guard = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = guard.write_all(line.as_bytes());
    let _ = guard.flush();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let bad_proto = args.iter().any(|a| a == "--bad-proto");
    let hang_ping = args.iter().any(|a| a == "--hang-ping");

    let out = Arc::new(Mutex::new(io::stdout()));
    let config_state = Arc::new(Mutex::new(Value::Null));
    let cancelled = Arc::new(Mutex::new(HashMap::<u64, Arc<AtomicBool>>::new()));

    let proto = if bad_proto {
        "cordis-process/999"
    } else {
        "cordis-process/1"
    };
    write_frame(
        &out,
        &json!({
            "type": "hello",
            "proto": proto,
            "worker_version": "0.1.10",
            "pid": std::process::id(),
            "capabilities": ["echo", "add", "env_probe", "sleep", "crash", "bad_response", "bad_json"]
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
                if !hang_ping {
                    let seq = frame.get("seq").and_then(Value::as_u64).unwrap_or(0);
                    write_frame(&out, &json!({ "type": "pong", "seq": seq }));
                }
            }
            Some("configure") => {
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                let cfg = frame.get("config").cloned().unwrap_or(Value::Null);
                *config_state.lock().unwrap_or_else(|e| e.into_inner()) = cfg;
                write_frame(&out, &json!({ "type": "res", "id": id, "ok": true }));
            }
            Some("cancel") => {
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                if let Some(flag) = cancelled.lock().unwrap_or_else(|e| e.into_inner()).get(&id) {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            Some("shutdown") => {
                break;
            }
            Some("req") => {
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                let method = frame
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let req_args = frame.get("args").cloned().unwrap_or(Value::Null);
                let corr = frame.get("correlation_id").cloned().unwrap_or(Value::Null);
                let caller = frame.get("caller").cloned().unwrap_or(Value::Null);

                let flag = Arc::new(AtomicBool::new(false));
                cancelled
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, Arc::clone(&flag));

                let out_clone = Arc::clone(&out);
                let cfg_clone = Arc::clone(&config_state);
                let cancel_map = Arc::clone(&cancelled);
                std::thread::spawn(move || {
                    match method.as_str() {
                        "echo" => {
                            let cfg = cfg_clone.lock().unwrap_or_else(|e| e.into_inner()).clone();
                            write_frame(
                                &out_clone,
                                &json!({
                                    "type": "res",
                                    "id": id,
                                    "ok": {
                                        "args": req_args,
                                        "correlation_id": corr,
                                        "caller": caller,
                                        "config": cfg,
                                        "pid": std::process::id()
                                    }
                                }),
                            );
                        }
                        "add" => {
                            let a = req_args.get("a").and_then(Value::as_i64).unwrap_or(0);
                            let b = req_args.get("b").and_then(Value::as_i64).unwrap_or(0);
                            write_frame(
                                &out_clone,
                                &json!({ "type": "res", "id": id, "ok": { "sum": a + b } }),
                            );
                        }
                        "env_probe" => {
                            let has_secret = std::env::var_os("CORDIS_TEST_SECRET_KEY").is_some();
                            let allowed = std::env::var("CORDIS_TEST_ALLOWED").ok();
                            write_frame(
                                &out_clone,
                                &json!({
                                    "type": "res",
                                    "id": id,
                                    "ok": { "has_secret": has_secret, "allowed": allowed }
                                }),
                            );
                        }
                        "sleep" => {
                            let ms = req_args.get("ms").and_then(Value::as_u64).unwrap_or(100);
                            let mut elapsed = 0u64;
                            while elapsed < ms && !flag.load(Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_millis(10));
                                elapsed += 10;
                            }
                            if flag.load(Ordering::SeqCst) {
                                write_frame(
                                    &out_clone,
                                    &json!({
                                        "type": "res",
                                        "id": id,
                                        "err": {
                                            "code": "worker.cancelled",
                                            "category": "cancel",
                                            "certainty": "unknown",
                                            "retry": "unknown",
                                            "message": "cancelled inside worker"
                                        }
                                    }),
                                );
                            } else {
                                write_frame(
                                    &out_clone,
                                    &json!({ "type": "res", "id": id, "ok": { "slept_ms": ms } }),
                                );
                            }
                        }
                        "crash" => {
                            std::process::exit(42);
                        }
                        "bad_response" => {
                            write_frame(
                                &out_clone,
                                &json!({
                                    "type": "res",
                                    "id": id,
                                    "ok": { "sum": "not-an-integer" }
                                }),
                            );
                        }
                        "bad_json" => {
                            let mut guard = out_clone.lock().unwrap_or_else(|e| e.into_inner());
                            let _ = guard.write_all(b"{broken-json-line\n");
                            let _ = guard.flush();
                        }
                        other => {
                            write_frame(
                                &out_clone,
                                &json!({
                                    "type": "res",
                                    "id": id,
                                    "err": {
                                        "code": "worker.unknown_method",
                                        "category": "business",
                                        "certainty": "not_executed",
                                        "retry": "never",
                                        "message": format!("unknown method `{other}`")
                                    }
                                }),
                            );
                        }
                    }
                    cancel_map
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                });
            }
            _ => {}
        }
    }
}
