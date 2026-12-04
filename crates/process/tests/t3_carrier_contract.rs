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

    // Unsupported schema keyword must fail fast at ProcessPlugin::apply mount time
    let bad_def_cfg = ProcessServiceConfig::new("t3badschema", 1, base_spec(vec![]))
        .with_methods(["add"])
        .with_method_schema(
            "add",
            MethodIoSchema::input_only(json!({
                "type": "object",
                "properties": { "a": { "type": "string", "pattern": "^[0-9]+$" } }
            })),
        );
    let mount_err = match app
        .plugin(
            Arc::new(ProcessPlugin::new("t3-bad-schema", bad_def_cfg)),
            Config::Null,
        )
        .await
    {
        Ok(_) => panic!("unsupported schema keyword must fail at mount time"),
        Err(err) => err,
    };
    let mount_err_msg = mount_err.to_string();
    assert!(
        mount_err_msg.contains("invalid IO schema") && mount_err_msg.contains("pattern"),
        "unexpected mount error: {mount_err_msg}"
    );
    assert!(
        app.root.get("t3badschema@1").is_none(),
        "invalid schema service must not be mounted"
    );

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

#[tokio::test]
async fn t3_streaming_credit_backpressure_errors_fallback_and_span_tree() {
    use cordis_core::{BoxFuture, CallContext, Dyn, ExternService};
    use rust_cordis_process::{
        ProcessPlugin, ProcessServiceConfig, SandboxEnforcement, SandboxPolicy,
    };

    let app = App::new();
    let traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(TraceCollector(Arc::clone(&traces)))));

    let cfg = ProcessServiceConfig::new("t3stream", 1, base_spec(vec![]))
        .with_methods([
            "echo",
            "sleep",
            "stats",
            "stream_range",
            "stream_fail",
            "stream_overflow",
        ])
        .with_stream_window(4);
    app.plugin(
        Arc::new(ProcessPlugin::new("t3-stream-plugin", cfg)),
        json!({}),
    )
    .await
    .expect("mount t3-stream-plugin");

    struct T1Parent {
        ctx: Ctx,
    }
    impl ExternService for T1Parent {
        fn service(&self) -> &str {
            "t1_parent"
        }
        fn version(&self) -> u32 {
            1
        }
        fn methods(&self) -> Vec<String> {
            vec!["call_value".to_string(), "call_stream_fwd".to_string()]
        }
        fn trace_native_calls(&self) -> bool {
            true
        }
        fn call(
            &self,
            _ctx: CallContext,
            method: String,
            args: Config,
        ) -> BoxFuture<cordis_core::Result<Config>> {
            let ctx = self.ctx.clone();
            Box::pin(async move {
                if method == "call_value" {
                    return ctx.call_iface("t3stream@1", 1, "echo", args).await;
                }
                let mut stream = ctx.call_iface_stream("t3stream@1", 1, "stream_range", args)?;
                let mut seqs = Vec::new();
                while let Some(chunk) = stream.next().await? {
                    seqs.push(chunk);
                }
                Ok(json!({ "chunks": seqs }))
            })
        }
    }

    app.plugin(
        plugin_fn("t1-parent-plugin", Inject::of(&["t3stream@1"]), |ctx, _| {
            Box::pin(async move {
                let s = Arc::new(T1Parent { ctx: ctx.clone() });
                ctx.provide("t1_parent", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .expect("mount t1-parent");

    // 1. T1 -> T3 value call propagates call_id & parent_call_id
    let val_out = app
        .root
        .with_correlation("corr-span-val")
        .call_iface("t1_parent", 1, "call_value", json!({ "k": 1 }))
        .await
        .expect("T1->T3 value call");
    assert!(val_out["call_id"].as_u64().unwrap_or(0) != 0);
    assert!(val_out["parent_call_id"].as_u64().unwrap_or(0) != 0);
    assert_ne!(val_out["call_id"], val_out["parent_call_id"]);

    // 2. T1 -> T3 streaming with credit backpressure across 16 chunks (window = 4)
    let stream_out = app
        .root
        .with_correlation("corr-span-stream")
        .call_iface("t1_parent", 1, "call_stream_fwd", json!({ "count": 16 }))
        .await
        .expect("T1->T3 stream call");
    let chunks = stream_out["chunks"].as_array().unwrap();
    assert_eq!(chunks.len(), 16);
    for (idx, ch) in chunks.iter().enumerate() {
        assert_eq!(ch["seq"], idx as u64);
        assert_eq!(ch["correlation_id"], "corr-span-stream");
        assert!(ch["call_id"].as_u64().unwrap_or(0) != 0);
        assert!(ch["parent_call_id"].as_u64().unwrap_or(0) != 0);
    }

    {
        let recs = traces.lock().unwrap();
        let p_stream = recs
            .iter()
            .find(|r| r.name.as_ref() == "t1_parent.call_stream_fwd")
            .expect("parent stream trace");
        let c_stream = recs
            .iter()
            .find(|r| r.name.as_ref() == "t3stream@1.stream_range")
            .expect("t3 stream trace");
        assert_eq!(c_stream.parent_call_id, p_stream.call_id);
        assert_eq!(chunks[0]["call_id"].as_u64(), Some(c_stream.call_id));
        assert_eq!(chunks[0]["parent_call_id"].as_u64(), Some(p_stream.call_id));
    }

    // 3. Consumer drop mid-stream cancels worker stream cleanly without hanging and never records Outcome::Ok
    let mut partial = app
        .root
        .with_correlation("corr-abandoned-stream")
        .call_iface_stream("t3stream@1", 1, "stream_range", json!({ "count": 100 }))
        .expect("open partial stream");
    let first = partial.next().await.expect("first chunk").expect("some");
    assert_eq!(first["seq"], 0);
    drop(partial);
    let mut worker_drained = false;
    for _ in 0..25 {
        let stats = app
            .root
            .call_iface("t3stream@1", 1, "stats", json!({}))
            .await
            .expect("stats");
        if stats["active_streams"] == 0 && stats["active_cancels"] == 0 {
            worker_drained = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        worker_drained,
        "InFlightGuard::drop must deliver Cancel to worker on dropped AsyncStream"
    );

    // Also verify dropping a timed-out T3 value call future sends Cancel to the worker.
    let _ = tokio::time::timeout(
        Duration::from_millis(40),
        app.root
            .call_iface("t3stream@1", 1, "sleep", json!({ "ms": 5000 })),
    )
    .await
    .expect_err("sleep must time out");
    let mut rpc_drained = false;
    for _ in 0..25 {
        let stats = app
            .root
            .call_iface("t3stream@1", 1, "stats", json!({}))
            .await
            .expect("stats after timeout");
        if stats["active_cancels"] == 0 {
            rpc_drained = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        rpc_drained,
        "InFlightGuard::drop must deliver Cancel to worker on dropped value call future"
    );
    {
        let recs = traces.lock().unwrap();
        for rec in recs
            .iter()
            .filter(|r| r.correlation_id.as_deref() == Some("corr-abandoned-stream"))
        {
            assert!(
                matches!(rec.outcome, Outcome::Err(_)),
                "abandoned stream must never record Outcome::Ok: {rec:?}"
            );
        }
    }

    // 4. Stream error propagation (`worker.stream_boom`)
    let mut failing = app
        .root
        .call_iface_stream(
            "t3stream@1",
            1,
            "stream_fail",
            json!({ "emit_before_fail": 2 }),
        )
        .expect("open failing stream");
    let mut seen_seqs = Vec::new();
    let err = loop {
        match failing.next().await {
            Ok(Some(ch)) => seen_seqs.push(ch["seq"].as_u64().unwrap()),
            Ok(None) => panic!("stream_fail must return Err(worker.stream_boom)"),
            Err(e) => break e,
        }
    };
    assert!(seen_seqs.len() <= 2);
    let payload = err.downcast_ref::<ErrorPayload>().expect("ErrorPayload");
    assert_eq!(payload.code, "worker.stream_boom");
    assert_eq!(payload.category, "business");

    // 5. Credit-window violation (`stream_overflow`) tears down worker with `process.protocol`
    let mut overflow = app
        .root
        .call_iface_stream("t3stream@1", 1, "stream_overflow", json!({ "count": 20 }))
        .expect("open overflow stream");
    // Hold consumer back briefly so worker's uncredited burst exceeds window (4 + 4 = 8 < 20).
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut saw_proto_err = false;
    for _ in 0..25 {
        match overflow.next().await {
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(e) => {
                let p = e.downcast_ref::<ErrorPayload>().expect("ErrorPayload");
                assert_eq!(p.code, "process.protocol");
                saw_proto_err = true;
                break;
            }
        }
    }
    assert!(
        saw_proto_err,
        "stream_overflow must trigger process.protocol"
    );
    app.close().await;

    // 6. Legacy `--no-stream` worker falls back transparently to single-value `Req`
    let app_legacy = App::new();
    let legacy_cfg =
        ProcessServiceConfig::new("t3legacy", 1, base_spec(vec!["--no-stream".to_string()]))
            .with_methods(["echo"]);
    app_legacy
        .plugin(
            Arc::new(ProcessPlugin::new("t3-legacy-plugin", legacy_cfg)),
            json!({}),
        )
        .await
        .expect("mount legacy");
    let mut legacy_stream = app_legacy
        .root
        .call_iface_stream("t3legacy@1", 1, "echo", json!({ "legacy": true }))
        .expect("open legacy stream");
    let one = legacy_stream.next().await.unwrap().unwrap();
    assert_eq!(one["args"]["legacy"], true);
    assert!(legacy_stream.next().await.unwrap().is_none());
    app_legacy.close().await;

    // 7. Advisory sandbox with `deny_ui_access` succeeds & reports truthful capabilities
    let mut adv_spec = base_spec(vec![]);
    adv_spec.sandbox = SandboxPolicy::default()
        .with_enforcement(SandboxEnforcement::Advisory)
        .with_deny_ui_access(true);
    let adv_sup = rust_cordis_process::WorkerSupervisor::new(adv_spec, json!({}));
    adv_sup
        .ensure_ready(&CancelToken::new())
        .await
        .expect("advisory sandbox must start");
    let caps = adv_sup
        .effective_sandbox_capabilities()
        .expect("capabilities");
    assert!(caps.env_filtered);
    assert!(caps.process_tree_isolated);
    assert!(!caps.network_isolated);
    assert_eq!(caps.ui_isolated, cfg!(windows));
    adv_sup.shutdown().await;
}

#[tokio::test]
async fn t3_sandbox_strict_rejects_unsupported_and_accepts_custom_launcher() {
    use rust_cordis_process::{
        LaunchedProcess, ProcessLauncher, SandboxCapabilities, SandboxPolicy,
    };

    // 1. Strict unsupported (`deny_network = true` on DefaultProcessLauncher) fails closed pre-spawn
    let mut strict_spec = base_spec(vec![]);
    strict_spec.sandbox = SandboxPolicy::strict().with_deny_network(true);
    let strict_sup = rust_cordis_process::WorkerSupervisor::new(strict_spec, json!({}));
    let err = strict_sup
        .ensure_ready(&CancelToken::new())
        .await
        .expect_err("strict unsupported capability must fail closed");
    assert_eq!(err.code, "process.sandbox_unsupported");
    assert_eq!(err.category, "policy");
    assert_eq!(err.certainty, "not_executed");

    // 2. Custom ProcessLauncher claiming `network_isolated = true` succeeds under Strict
    #[derive(Debug)]
    struct MockNetworkSandboxLauncher;
    impl ProcessLauncher for MockNetworkSandboxLauncher {
        fn name(&self) -> &str {
            "mock-net-sandbox"
        }
        fn supported_capabilities(&self, policy: &SandboxPolicy) -> SandboxCapabilities {
            SandboxCapabilities {
                env_filtered: true,
                process_tree_isolated: true,
                resource_limits_applied: false,
                no_new_privs: policy.deny_privilege_escalation,
                ui_isolated: policy.deny_ui_access,
                network_isolated: policy.deny_network,
                fs_isolated: !policy.writable_paths.is_empty(),
            }
        }
        fn spawn(
            &self,
            cmd: &mut Command,
            policy: &SandboxPolicy,
        ) -> std::io::Result<LaunchedProcess> {
            let child = cmd.spawn()?;
            Ok(LaunchedProcess {
                child,
                capabilities: self.supported_capabilities(policy),
            })
        }
    }

    let custom_spec = base_spec(vec![])
        .with_sandbox(SandboxPolicy::strict().with_deny_network(true))
        .with_launcher(Arc::new(MockNetworkSandboxLauncher));
    let custom_sup = rust_cordis_process::WorkerSupervisor::new(custom_spec, json!({}));
    custom_sup
        .ensure_ready(&CancelToken::new())
        .await
        .expect("custom launcher providing network_isolated must pass Strict");
    let caps = custom_sup
        .effective_sandbox_capabilities()
        .expect("capabilities");
    assert!(caps.network_isolated);
    custom_sup.shutdown().await;

    // 3. Dishonest launcher (claims `network_isolated = true` pre-spawn, returns `false` post-spawn)
    //    must fail closed post-spawn AND terminate/reap the child process.
    #[derive(Debug)]
    struct DishonestSandboxLauncher;
    impl ProcessLauncher for DishonestSandboxLauncher {
        fn name(&self) -> &str {
            "dishonest-sandbox"
        }
        fn supported_capabilities(&self, policy: &SandboxPolicy) -> SandboxCapabilities {
            SandboxCapabilities {
                env_filtered: true,
                process_tree_isolated: true,
                resource_limits_applied: false,
                no_new_privs: policy.deny_privilege_escalation,
                ui_isolated: policy.deny_ui_access,
                network_isolated: policy.deny_network,
                fs_isolated: false,
            }
        }
        fn spawn(
            &self,
            cmd: &mut Command,
            _policy: &SandboxPolicy,
        ) -> std::io::Result<LaunchedProcess> {
            let child = cmd.spawn()?;
            Ok(LaunchedProcess {
                child,
                capabilities: SandboxCapabilities::default(),
            })
        }
    }

    let dishonest_spec = base_spec(vec![])
        .with_sandbox(SandboxPolicy::strict().with_deny_network(true))
        .with_launcher(Arc::new(DishonestSandboxLauncher));
    let dishonest_sup = rust_cordis_process::WorkerSupervisor::new(dishonest_spec, json!({}));
    let post_err = dishonest_sup
        .ensure_ready(&CancelToken::new())
        .await
        .expect_err("post-spawn capability mismatch must fail closed");
    assert_eq!(post_err.code, "process.sandbox_unsupported");
    assert_eq!(post_err.category, "policy");
    assert_eq!(post_err.certainty, "not_executed");
    assert!(dishonest_sup.current_worker_pid().is_none());
}
