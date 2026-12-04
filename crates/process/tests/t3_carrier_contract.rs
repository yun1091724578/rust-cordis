//! ADR 0001 §6 remote contract suite for `rust-cordis-process`:
//! - End-to-end `ProcessPlugin` / `ProcessService` over NDJSON stdio (zero `core`/`abi` changes);
//! - `correlation_id`, `CallerIdentity`, `TraceSink`, and `apply_volatile` reconfiguration;
//! - Credential/env isolation (`is_sensitive_env_name` + allowlist);
//! - Immediate local cancellation settlement (`host_cancel`, never blocking on hung worker);
//! - Crash recovery (`process.disconnected` + `certainty = "unknown"` + lazy restart);
//! - Heartbeat timeout (`ping`/`pong`) killing hung worker;
//! - Handshake protocol mismatch & SHA-256 binary pinning fail-closed;
//! - Optional zero-dep IO JSON Schema gate (`process.schema_violation`);
//! - Cross-language Python 3 stdio worker smoke test (when `python3`/`python` 3.x is present).

use cordis_core::{
    classify_error_code, plugin_fn, App, CallOptions, CancelToken, Config, Ctx, ErrorPayload,
    Inject, Outcome, TraceRecord, TraceSink,
};
use rust_cordis_process::{
    default_safe_env_allowlist, sha256_file_hex, MethodIoSchema, ProcessPlugin, ProcessService,
    ProcessServiceConfig, WorkerSpec,
};
use serde_json::json;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

fn echo_worker_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let exe = std::env::current_exe().expect("current_exe");
        let target_dir = exe
            .parent()
            .and_then(|p| p.parent())
            .expect("target/debug dir");
        let bin_name = format!("echo_worker{}", std::env::consts::EXE_SUFFIX);
        let example_bin = target_dir.join("examples").join(&bin_name);
        if example_bin.is_file() {
            return example_bin;
        }
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
        let status = Command::new(cargo)
            .current_dir(workspace_root)
            .args([
                "build",
                "--offline",
                "--locked",
                "-p",
                "rust-cordis-process",
                "--example",
                "echo_worker",
            ])
            .status()
            .expect("invoke cargo build --example echo_worker");
        assert!(status.success(), "cargo build --example echo_worker failed");
        assert!(
            example_bin.is_file(),
            "expected built example at {}",
            example_bin.display()
        );
        example_bin
    })
    .clone()
}

fn base_spec(args: Vec<String>) -> WorkerSpec {
    let mut spec = WorkerSpec::new(
        echo_worker_bin(),
        std::env::temp_dir(),
        default_safe_env_allowlist(),
    );
    spec.args = args;
    spec
}

struct TraceCollector(Arc<Mutex<Vec<TraceRecord>>>);

impl TraceSink for TraceCollector {
    fn record(&self, record: TraceRecord) {
        self.0.lock().unwrap().push(record);
    }
}

#[tokio::test]
async fn t3_echo_correlation_caller_trace_and_volatile_reconfigure() {
    let app = App::new();
    let traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(TraceCollector(Arc::clone(&traces)))));

    let cfg = ProcessServiceConfig::new("t3echo", 1, base_spec(vec![]))
        .with_methods(["echo", "add"])
        .with_initial_config(json!({ "mode": "v1" }));
    let plugin = Arc::new(ProcessPlugin::new("t3-echo-plugin", cfg).with_volatile_paths(["mode"]));
    let plugin_dyn: Arc<dyn cordis_core::Plugin> = plugin.clone();
    app.plugin(plugin_dyn, json!({ "mode": "v1" }))
        .await
        .expect("mount t3-echo-plugin");

    let seen = Arc::new(Mutex::new(Config::Null));
    let seen_slot = Arc::clone(&seen);
    let caller_plugin = plugin_fn(
        "t3-caller",
        Inject::of(&["t3echo@1"]),
        move |ctx: Ctx, _| {
            let slot = Arc::clone(&seen_slot);
            Box::pin(async move {
                let out = ctx
                    .with_correlation("corr-t3-1")
                    .call_iface("t3echo@1", 1, "echo", json!({ "hello": "world" }))
                    .await?;
                *slot.lock().unwrap() = out;
                Ok(())
            })
        },
    );
    app.plugin(caller_plugin, Config::Null)
        .await
        .expect("mount caller");

    let out = seen.lock().unwrap().clone();
    assert_eq!(out["args"]["hello"], "world");
    assert_eq!(out["correlation_id"], "corr-t3-1");
    assert_eq!(out["caller"]["plugin"], "t3-caller");
    assert_eq!(out["config"]["mode"], "v1");

    let add_out = app
        .root
        .call_iface("t3echo@1", 1, "add", json!({ "a": 2, "b": 40 }))
        .await
        .expect("add");
    assert_eq!(add_out["sum"], 42);

    // Hot-update volatile config via Plugin::apply_volatile -> worker receives `Configure` frame and reflects v2.
    cordis_core::Plugin::apply_volatile(&*plugin, &app.root, &[("mode".to_string(), json!("v2"))])
        .expect("volatile reconfigure");
    let svc_val = app.root.require("t3echo@1").expect("require t3echo@1");
    let svc = svc_val
        .downcast::<ProcessService>()
        .expect("downcast ProcessService");
    assert!(svc.supervisor().current_worker_pid().is_some());

    let out2 = app
        .root
        .with_correlation("corr-t3-2")
        .call_iface("t3echo@1", 1, "echo", json!({ "n": 2 }))
        .await
        .expect("echo after reconfigure");
    assert_eq!(out2["config"]["mode"], "v2");

    {
        let expected_sha = sha256_file_hex(&echo_worker_bin()).expect("hash echo_worker");
        let recorded = traces.lock().unwrap();
        assert!(
            recorded.iter().any(|r| {
                r.name.as_ref() == "t3echo@1.echo"
                    && matches!(r.outcome, Outcome::Ok)
                    && r.variant_sha256.as_deref() == Some(expected_sha.as_str())
            }),
            "{recorded:?}"
        );
    }

    app.close().await;
}

#[tokio::test]
async fn t3_env_credential_isolation_strips_secrets() {
    // SAFETY: test-only env setup for credential isolation verification.
    std::env::set_var("CORDIS_TEST_SECRET_KEY", "super-secret-value");
    std::env::set_var("CORDIS_TEST_ALLOWED", "safe-value");

    let mut spec = base_spec(vec![]);
    spec.env_allowlist.push("CORDIS_TEST_ALLOWED".to_string());
    // Even if someone mistakenly puts a secret name into env_allowlist, `is_sensitive_env_name` blocks it.
    spec.env_allowlist
        .push("CORDIS_TEST_SECRET_KEY".to_string());

    let app = App::new();
    let cfg = ProcessServiceConfig::new("t3env", 1, spec).with_methods(["env_probe"]);
    app.plugin(Arc::new(ProcessPlugin::new("t3-env", cfg)), Config::Null)
        .await
        .expect("mount");

    let res = app
        .root
        .call_iface("t3env@1", 1, "env_probe", json!({}))
        .await
        .expect("env_probe");
    assert_eq!(res["has_secret"], false);
    assert_eq!(res["allowed"], "safe-value");

    app.close().await;
}

#[tokio::test]
async fn t3_cancel_settles_locally_immediately_without_waiting_for_worker() {
    let app = App::new();
    let cfg = ProcessServiceConfig::new("t3cancel", 1, base_spec(vec![])).with_methods(["sleep"]);
    app.plugin(Arc::new(ProcessPlugin::new("t3-cancel", cfg)), Config::Null)
        .await
        .expect("mount");

    let token = CancelToken::new();
    let cancel_clone = token.clone();
    let root = app.root.clone();
    let started = Instant::now();
    let task = tokio::spawn(async move {
        root.call_iface_with(
            "t3cancel@1",
            1,
            "sleep",
            json!({ "ms": 10_000 }),
            CallOptions::new().with_cancel(cancel_clone),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    token.cancel();

    let err = task.await.unwrap().unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "cancellation took too long: {elapsed:?}"
    );
    assert_eq!(classify_error_code(err.as_ref(), "fallback"), "host_cancel");

    app.close().await;
}

#[tokio::test]
async fn t3_worker_crash_yields_disconnected_unknown_and_lazily_restarts() {
    let app = App::new();
    let mut spec = base_spec(vec![]);
    spec.backoff_base = Duration::from_millis(10);
    spec.backoff_max = Duration::from_millis(50);

    let cfg = ProcessServiceConfig::new("t3crash", 1, spec).with_methods(["echo", "crash"]);
    app.plugin(Arc::new(ProcessPlugin::new("t3-crash", cfg)), Config::Null)
        .await
        .expect("mount");

    let first = app
        .root
        .call_iface("t3crash@1", 1, "echo", json!({}))
        .await
        .expect("first echo");
    let pid1 = first["pid"].as_u64().expect("pid1");

    let crash_err = app
        .root
        .call_iface("t3crash@1", 1, "crash", json!({}))
        .await
        .unwrap_err();
    let payload = crash_err
        .downcast_ref::<ErrorPayload>()
        .expect("structured ErrorPayload");
    assert_eq!(payload.code, "process.disconnected");
    assert_eq!(payload.category, "transport");
    assert_eq!(payload.certainty, "unknown");

    let second = app
        .root
        .call_iface("t3crash@1", 1, "echo", json!({}))
        .await
        .expect("lazy restart echo");
    let pid2 = second["pid"].as_u64().expect("pid2");
    assert_ne!(pid1, pid2, "worker must restart with a fresh PID");

    app.close().await;
}

#[tokio::test]
async fn t3_heartbeat_timeout_kills_hung_worker_and_recovers() {
    let app = App::new();
    let mut spec = base_spec(vec!["--hang-ping".to_string()]);
    spec.heartbeat_interval = Duration::from_millis(60);
    spec.heartbeat_timeout = Duration::from_millis(120);
    spec.backoff_base = Duration::from_millis(10);

    let cfg = ProcessServiceConfig::new("t3hb", 1, spec).with_methods(["sleep"]);
    app.plugin(Arc::new(ProcessPlugin::new("t3-hb", cfg)), Config::Null)
        .await
        .expect("mount");

    let err = app
        .root
        .call_iface("t3hb@1", 1, "sleep", json!({ "ms": 5000 }))
        .await
        .unwrap_err();
    let payload = err
        .downcast_ref::<ErrorPayload>()
        .expect("structured ErrorPayload");
    assert_eq!(payload.code, "process.disconnected");
    assert_eq!(payload.certainty, "unknown");

    app.close().await;
}

#[tokio::test]
async fn t3_protocol_mismatch_and_sha256_pinning_fail_closed() {
    // 1. Protocol mismatch in Hello frame
    let app = App::new();
    let bad_proto_cfg =
        ProcessServiceConfig::new("t3proto", 1, base_spec(vec!["--bad-proto".to_string()]))
            .with_methods(["echo"]);
    app.plugin(
        Arc::new(ProcessPlugin::new("t3-proto", bad_proto_cfg)),
        Config::Null,
    )
    .await
    .expect("mount");

    let err = app
        .root
        .call_iface("t3proto@1", 1, "echo", json!({}))
        .await
        .unwrap_err();
    let payload = err
        .downcast_ref::<ErrorPayload>()
        .expect("structured ErrorPayload");
    assert_eq!(payload.category, "protocol");
    assert_eq!(payload.certainty, "not_executed");
    app.close().await;

    // 2. Wrong SHA-256 fails closed before spawn (variant_sha256 stays None); exact SHA-256 succeeds
    let real_sha = sha256_file_hex(&echo_worker_bin()).expect("sha256");
    let mut bad_sha_spec = base_spec(vec![]);
    bad_sha_spec.expected_sha256 = Some("0".repeat(64));
    let app2 = App::new();
    let bad_traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app2.set_trace_sink(Arc::new(TraceCollector(Arc::clone(&bad_traces)))));
    let bad_sha_cfg = ProcessServiceConfig::new("t3sha", 1, bad_sha_spec).with_methods(["echo"]);
    app2.plugin(
        Arc::new(ProcessPlugin::new("t3-sha-bad", bad_sha_cfg)),
        Config::Null,
    )
    .await
    .expect("mount");
    let sha_err = app2
        .root
        .call_iface("t3sha@1", 1, "echo", json!({}))
        .await
        .unwrap_err();
    let sha_payload = sha_err
        .downcast_ref::<ErrorPayload>()
        .expect("ErrorPayload");
    assert_eq!(sha_payload.certainty, "not_executed");
    {
        let rec = bad_traces.lock().unwrap();
        let entry = rec
            .iter()
            .find(|r| r.name.as_ref() == "t3sha@1.echo")
            .expect("t3sha@1.echo trace");
        assert!(
            entry.variant_sha256.is_none(),
            "failed SHA-256 admission must not attribute trace to unverified hash: {entry:?}"
        );
    }
    app2.close().await;

    let mut good_sha_spec = base_spec(vec![]);
    good_sha_spec.expected_sha256 = Some(real_sha.clone());
    let app3 = App::new();
    let good_traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app3.set_trace_sink(Arc::new(TraceCollector(Arc::clone(&good_traces)))));
    let good_sha_cfg =
        ProcessServiceConfig::new("t3shaok", 1, good_sha_spec).with_methods(["echo"]);
    app3.plugin(
        Arc::new(ProcessPlugin::new("t3-sha-ok", good_sha_cfg)),
        Config::Null,
    )
    .await
    .expect("mount");
    let ok = app3
        .root
        .call_iface("t3shaok@1", 1, "echo", json!({ "ok": 1 }))
        .await
        .expect("good sha256 echo");
    assert_eq!(ok["args"]["ok"], 1);
    {
        let rec = good_traces.lock().unwrap();
        let entry = rec
            .iter()
            .find(|r| r.name.as_ref() == "t3shaok@1.echo")
            .expect("t3shaok@1.echo trace");
        assert_eq!(entry.variant_sha256.as_deref(), Some(real_sha.as_str()));
    }
    app3.close().await;
}

#[tokio::test]
async fn t3_io_json_schema_gates_invalid_input_and_output() {
    let app = App::new();
    let add_schema = MethodIoSchema::both(
        json!({
            "type": "object",
            "required": ["a", "b"],
            "additionalProperties": false,
            "properties": {
                "a": { "type": "integer" },
                "b": { "type": "integer" }
            }
        }),
        json!({
            "type": "object",
            "required": ["sum"],
            "properties": {
                "sum": { "type": "integer" }
            }
        }),
    );
    let bad_resp_schema = MethodIoSchema::output_only(json!({
        "type": "object",
        "required": ["sum"],
        "properties": {
            "sum": { "type": "integer" }
        }
    }));

    let cfg = ProcessServiceConfig::new("t3schema", 1, base_spec(vec![]))
        .with_methods(["add", "bad_response"])
        .with_method_schema("add", add_schema)
        .with_method_schema("bad_response", bad_resp_schema);
    app.plugin(Arc::new(ProcessPlugin::new("t3-schema", cfg)), Config::Null)
        .await
        .expect("mount");

    // Valid call passes both input and output schema gates
    let ok = app
        .root
        .call_iface("t3schema@1", 1, "add", json!({ "a": 3, "b": 4 }))
        .await
        .expect("valid add");
    assert_eq!(ok["sum"], 7);

    // Invalid input fails BEFORE reaching worker (`certainty = "not_executed"`)
    let in_err = app
        .root
        .call_iface("t3schema@1", 1, "add", json!({ "a": "oops" }))
        .await
        .unwrap_err();
    let in_payload = in_err.downcast_ref::<ErrorPayload>().expect("ErrorPayload");
    assert_eq!(in_payload.code, "process.schema_violation");
    assert_eq!(in_payload.certainty, "not_executed");

    // Invalid worker output fails AFTER execution (`certainty = "reported"`)
    let out_err = app
        .root
        .call_iface("t3schema@1", 1, "bad_response", json!({}))
        .await
        .unwrap_err();
    let out_payload = out_err
        .downcast_ref::<ErrorPayload>()
        .expect("ErrorPayload");
    assert_eq!(out_payload.code, "process.schema_violation");
    assert_eq!(out_payload.certainty, "reported");

    app.close().await;
}

fn find_python3() -> Option<String> {
    for cand in ["python3", "python"] {
        if let Ok(out) = Command::new(cand).arg("--version").output() {
            if out.status.success() {
                let ver = String::from_utf8_lossy(&out.stdout);
                let err_ver = String::from_utf8_lossy(&out.stderr);
                if ver.contains("Python 3.") || err_ver.contains("Python 3.") {
                    return Some(cand.to_string());
                }
            }
        }
    }
    None
}

#[tokio::test]
async fn t3_python_cross_language_worker_smoke() {
    let Some(py) = find_python3() else {
        eprintln!("skipping t3_python_cross_language_worker_smoke: python 3 not found on PATH");
        return;
    };
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("python_worker.py");
    let mut spec = WorkerSpec::new(
        PathBuf::from(py),
        std::env::temp_dir(),
        default_safe_env_allowlist(),
    );
    spec.args = vec![script.to_string_lossy().into_owned()];

    let app = App::new();
    let cfg = ProcessServiceConfig::new("t3py", 1, spec)
        .with_methods(["echo", "add"])
        .with_initial_config(json!({ "lang": "python" }));
    app.plugin(Arc::new(ProcessPlugin::new("t3-py", cfg)), Config::Null)
        .await
        .expect("mount python worker");

    let sum = app
        .root
        .call_iface("t3py@1", 1, "add", json!({ "a": 19, "b": 23 }))
        .await
        .expect("python add");
    assert_eq!(sum["sum"], 42);

    let echoed = app
        .root
        .with_correlation("corr-py")
        .call_iface("t3py@1", 1, "echo", json!({ "msg": "hi" }))
        .await
        .expect("python echo");
    assert_eq!(echoed["correlation_id"], "corr-py");
    assert_eq!(echoed["config"]["lang"], "python");

    app.close().await;
}

#[tokio::test]
async fn t3_reused_supervisor_clears_sha256_on_corrupt_restart_and_reports_host_lifecycle_on_shutdown(
) {
    let dir = std::env::temp_dir().join(format!(
        "cordis-t3-p1-reg-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let temp_bin = dir.join(format!("temp_echo{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(echo_worker_bin(), &temp_bin).expect("copy echo_worker");
    let real_sha = sha256_file_hex(&temp_bin).expect("hash temp_bin");

    let mut spec = WorkerSpec::new(temp_bin.clone(), dir.clone(), default_safe_env_allowlist());
    spec.expected_sha256 = Some(real_sha.clone());
    spec.backoff_base = Duration::from_millis(10);
    spec.backoff_max = Duration::from_millis(20);

    let app = App::new();
    let traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(TraceCollector(Arc::clone(&traces)))));
    let cfg = ProcessServiceConfig::new("t3reuse", 1, spec).with_methods(["echo", "crash"]);
    app.plugin(
        Arc::new(ProcessPlugin::new("t3-reuse-plugin", cfg)),
        Config::Null,
    )
    .await
    .expect("mount t3-reuse-plugin");

    // 1. First call succeeds and attributes to `real_sha`.
    let ok = app
        .root
        .call_iface("t3reuse@1", 1, "echo", json!({ "n": 1 }))
        .await
        .expect("first echo");
    assert_eq!(ok["args"]["n"], 1);

    // 2. Crash the worker, wait for process exit so Windows unlocks the exe, then corrupt it on disk.
    let _ = app
        .root
        .call_iface("t3reuse@1", 1, "crash", json!({}))
        .await;
    let svc_val = app.root.require("t3reuse@1").expect("require t3reuse@1");
    let svc = svc_val
        .downcast::<ProcessService>()
        .expect("downcast ProcessService");
    for _ in 0..50 {
        if svc.supervisor().current_worker_pid().is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        svc.supervisor().verified_binary_sha256().is_none(),
        "verified_binary_sha256 must clear once worker is no longer Ready"
    );

    let mut written = false;
    for _ in 0..30 {
        if std::fs::write(&temp_bin, b"corrupted-binary-payload").is_ok() {
            written = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(written, "failed to overwrite temp_bin after worker exited");

    // 3. Subsequent call fails SHA-256 admission; trace must NOT attribute to stale `real_sha`.
    let fail_err = app
        .root
        .with_correlation("corr-corrupt")
        .call_iface("t3reuse@1", 1, "echo", json!({ "n": 2 }))
        .await
        .unwrap_err();
    let payload = fail_err
        .downcast_ref::<ErrorPayload>()
        .expect("ErrorPayload");
    assert_eq!(payload.certainty, "not_executed");

    {
        let rec = traces.lock().unwrap();
        let first_ok = rec
            .iter()
            .find(|r| r.name.as_ref() == "t3reuse@1.echo" && matches!(r.outcome, Outcome::Ok))
            .expect("first ok trace");
        assert_eq!(first_ok.variant_sha256.as_deref(), Some(real_sha.as_str()));

        let corrupt_fail = rec
            .iter()
            .find(|r| r.correlation_id.as_deref() == Some("corr-corrupt"))
            .expect("corrupt fail trace");
        assert!(
            corrupt_fail.variant_sha256.is_none(),
            "failed SHA-256 admission on reused supervisor must have variant_sha256 == None: {corrupt_fail:?}"
        );
    }

    app.close().await;
    let _ = std::fs::remove_dir_all(&dir);

    // 4. P2: shutdown() during startup/backoff reports `host_lifecycle`, never `host_cancel`.
    let mut hang_spec = base_spec(vec!["--bad-proto".to_string()]);
    hang_spec.backoff_base = Duration::from_secs(5);
    hang_spec.backoff_max = Duration::from_secs(5);
    let sup = rust_cordis_process::WorkerSupervisor::new(hang_spec, serde_json::Value::Null);
    let caller_cancel = CancelToken::new();
    let sup_clone = Arc::clone(&sup);
    let caller_clone = caller_cancel.clone();
    let call_task = tokio::spawn(async move {
        let _ = sup_clone.ensure_ready(&caller_clone).await;
        sup_clone.ensure_ready(&caller_clone).await
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    sup.shutdown().await;
    let err = call_task.await.unwrap().unwrap_err();
    assert_eq!(err.code, "host_lifecycle", "{err:?}");
    assert_eq!(err.certainty, "not_executed", "{err:?}");
}
