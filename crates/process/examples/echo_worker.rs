//! Minimal zero-extra-dep Rust stdio worker speaking `cordis-process/1` for T3 contract tests.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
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
    let no_stream = args.iter().any(|a| a == "--no-stream");

    let out = Arc::new(Mutex::new(io::stdout()));
    let config_state = Arc::new(Mutex::new(Value::Null));
    let cancelled = Arc::new(Mutex::new(HashMap::<u64, Arc<AtomicBool>>::new()));
    let stream_credits = Arc::new(Mutex::new(HashMap::<u64, Arc<(Mutex<u32>, Condvar)>>::new()));

    let proto = if bad_proto {
        "cordis-process/999"
    } else {
        "cordis-process/1"
    };
    let mut caps = vec![
        "echo",
        "add",
        "env_probe",
        "sleep",
        "stats",
        "crash",
        "bad_response",
        "bad_json",
    ];
    if !no_stream {
        caps.push("stream");
    }
    write_frame(
        &out,
        &json!({
            "type": "hello",
            "proto": proto,
            "worker_version": "0.1.10",
            "pid": std::process::id(),
            "capabilities": caps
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
                if let Some(gate) = stream_credits
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&id)
                {
                    gate.1.notify_all();
                }
            }
            Some("stream_credit") => {
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                let delta = frame.get("credits").and_then(Value::as_u64).unwrap_or(0) as u32;
                if let Some(gate) = stream_credits
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&id)
                {
                    let mut c = gate.0.lock().unwrap_or_else(|e| e.into_inner());
                    *c = c.saturating_add(delta);
                    gate.1.notify_all();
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
                let call_id = frame.get("call_id").cloned().unwrap_or(Value::Null);
                let parent_call_id = frame.get("parent_call_id").cloned().unwrap_or(Value::Null);

                let flag = Arc::new(AtomicBool::new(false));
                cancelled
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, Arc::clone(&flag));

                let out_clone = Arc::clone(&out);
                let cfg_clone = Arc::clone(&config_state);
                let cancel_map = Arc::clone(&cancelled);
                let credits_map = Arc::clone(&stream_credits);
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
                                        "call_id": call_id,
                                        "parent_call_id": parent_call_id,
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
                        "stats" => {
                            let active_streams =
                                credits_map.lock().unwrap_or_else(|e| e.into_inner()).len();
                            let active_cancels = cancel_map
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .keys()
                                .filter(|&&k| k != id)
                                .count();
                            write_frame(
                                &out_clone,
                                &json!({
                                    "type": "res",
                                    "id": id,
                                    "ok": {
                                        "active_streams": active_streams,
                                        "active_cancels": active_cancels,
                                    }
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
            Some("req_stream") => {
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                let method = frame
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let req_args = frame.get("args").cloned().unwrap_or(Value::Null);
                let initial_credits = frame
                    .get("initial_credits")
                    .and_then(Value::as_u64)
                    .unwrap_or(1) as u32;
                let corr = frame.get("correlation_id").cloned().unwrap_or(Value::Null);
                let call_id = frame.get("call_id").cloned().unwrap_or(Value::Null);
                let parent_call_id = frame.get("parent_call_id").cloned().unwrap_or(Value::Null);

                let flag = Arc::new(AtomicBool::new(false));
                cancelled
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, Arc::clone(&flag));
                let gate = Arc::new((Mutex::new(initial_credits), Condvar::new()));
                stream_credits
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, Arc::clone(&gate));

                let out_clone = Arc::clone(&out);
                let cancel_map = Arc::clone(&cancelled);
                let credit_map = Arc::clone(&stream_credits);
                std::thread::spawn(move || {
                    let wait_credit = || -> bool {
                        let mut c = gate.0.lock().unwrap_or_else(|e| e.into_inner());
                        while *c == 0 && !flag.load(Ordering::SeqCst) {
                            c = gate.1.wait(c).unwrap_or_else(|e| e.into_inner());
                        }
                        if flag.load(Ordering::SeqCst) {
                            return false;
                        }
                        *c -= 1;
                        true
                    };

                    match method.as_str() {
                        "stream_range" => {
                            let count = req_args.get("count").and_then(Value::as_u64).unwrap_or(3);
                            let mut cancelled_mid = false;
                            for seq in 0..count {
                                if !wait_credit() {
                                    cancelled_mid = true;
                                    break;
                                }
                                write_frame(
                                    &out_clone,
                                    &json!({
                                        "type": "stream_chunk",
                                        "id": id,
                                        "chunk": {
                                            "seq": seq,
                                            "call_id": call_id,
                                            "parent_call_id": parent_call_id,
                                            "correlation_id": corr,
                                        }
                                    }),
                                );
                            }
                            if cancelled_mid {
                                write_frame(
                                    &out_clone,
                                    &json!({
                                        "type": "stream_end",
                                        "id": id,
                                        "err": {
                                            "code": "worker.cancelled",
                                            "category": "cancel",
                                            "certainty": "unknown",
                                            "retry": "unknown",
                                            "message": "stream cancelled inside worker"
                                        }
                                    }),
                                );
                            } else {
                                write_frame(&out_clone, &json!({ "type": "stream_end", "id": id }));
                            }
                        }
                        "stream_fail" => {
                            let emit_before_fail = req_args
                                .get("emit_before_fail")
                                .and_then(Value::as_u64)
                                .unwrap_or(1);
                            for seq in 0..emit_before_fail {
                                if !wait_credit() {
                                    break;
                                }
                                write_frame(
                                    &out_clone,
                                    &json!({
                                        "type": "stream_chunk",
                                        "id": id,
                                        "chunk": { "seq": seq }
                                    }),
                                );
                            }
                            write_frame(
                                &out_clone,
                                &json!({
                                    "type": "stream_end",
                                    "id": id,
                                    "err": {
                                        "code": "worker.stream_boom",
                                        "category": "business",
                                        "certainty": "reported",
                                        "retry": "never",
                                        "message": "intentional stream failure"
                                    }
                                }),
                            );
                        }
                        "stream_overflow" => {
                            let count = req_args.get("count").and_then(Value::as_u64).unwrap_or(10);
                            for seq in 0..count {
                                write_frame(
                                    &out_clone,
                                    &json!({
                                        "type": "stream_chunk",
                                        "id": id,
                                        "chunk": { "seq": seq }
                                    }),
                                );
                            }
                            write_frame(&out_clone, &json!({ "type": "stream_end", "id": id }));
                        }
                        other => {
                            write_frame(
                                &out_clone,
                                &json!({
                                    "type": "stream_end",
                                    "id": id,
                                    "err": {
                                        "code": "worker.unknown_method",
                                        "category": "business",
                                        "certainty": "not_executed",
                                        "retry": "never",
                                        "message": format!("unknown stream method `{other}`")
                                    }
                                }),
                            );
                        }
                    }

                    cancel_map
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    credit_map
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                });
            }
            _ => {}
        }
    }
}
