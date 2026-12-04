use cordis_core::{App, CallOptions, Outcome, Plugin, TraceRecord, TraceSink};
use modular_service_host::{compute_process_plugin, GatewayPlugin, KvPlugin, PolicyPlugin};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct TraceCollector(Arc<Mutex<Vec<TraceRecord>>>);

impl TraceSink for TraceCollector {
    fn record(&self, record: TraceRecord) {
        self.0.lock().unwrap().push(record);
    }
}

fn find_worker_bin() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let target_dir = exe
        .parent()
        .and_then(|p| p.parent())
        .expect("target debug dir");
    let name = if cfg!(windows) {
        "modular-compute-worker.exe"
    } else {
        "modular-compute-worker"
    };
    let bin = target_dir.join(name);
    if !bin.exists() {
        let status = std::process::Command::new(env!("CARGO"))
            .args([
                "build",
                "--locked",
                "--offline",
                "-p",
                "modular-service-host",
                "--bin",
                "modular-compute-worker",
            ])
            .status()
            .expect("build modular-compute-worker");
        assert!(status.success(), "failed building modular-compute-worker");
    }
    bin
}

#[tokio::test]
async fn modular_service_host_t1_t3_volatile_correlation_schema_and_recovery() {
    let worker_bin = find_worker_bin();
    let expected_worker_sha = cordis_process::sha256_file_hex(&worker_bin).expect("hash worker");
    let app = App::new();
    let traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(TraceCollector(Arc::clone(&traces)))));

    let policy_plugin = Arc::new(PolicyPlugin::new());
    app.plugin(Arc::new(KvPlugin), json!({}))
        .await
        .expect("mount kv@1");
    app.plugin(
        Arc::clone(&policy_plugin) as Arc<dyn Plugin>,
        json!({ "max_value_bytes": 64 }),
    )
    .await
    .expect("mount policy@1");
    app.plugin(Arc::new(compute_process_plugin(worker_bin)), json!({}))
        .await
        .expect("mount compute@1");
    app.plugin(Arc::new(GatewayPlugin), json!({}))
        .await
        .expect("mount gateway@1");

    // 1. Happy path through T1 gateway -> T1 policy -> T3 compute -> T1 kv with shared correlation_id
    let reply = app
        .root
        .call_iface_with(
            "gateway@1",
            1,
            "handle",
            json!(["corr-42", "k1", "cordis host"]),
            CallOptions::new(),
        )
        .await
        .expect("gateway handle");
    assert_eq!(reply["stored"], "CORDIS HOST");
    assert_eq!(reply["len"], 11);

    let stored = app
        .root
        .call_iface_with("kv@1", 1, "get", json!(["k1"]), CallOptions::new())
        .await
        .expect("kv get");
    assert_eq!(stored, json!("CORDIS HOST"));

    // Verify multi-hop TraceSink attribution with shared correlation_id
    {
        let rec = traces.lock().unwrap();
        let hops: Vec<&str> = rec
            .iter()
            .filter(|t| t.correlation_id.as_deref() == Some("corr-42"))
            .map(|t| t.name.as_ref())
            .collect();
        assert!(hops.contains(&"policy@1.check"), "{hops:?}");
        assert!(hops.contains(&"compute@1.transform"), "{hops:?}");
        assert!(hops.contains(&"kv@1.put"), "{hops:?}");
        assert!(
            rec.iter().any(|t| t.name.as_ref() == "gateway@1.handle"
                && matches!(t.outcome, Outcome::Ok)
                && t.callee_uid > 0
                && t.variant_sha256.is_none()),
            "{rec:?}"
        );
        assert!(
            rec.iter().any(|t| t.name.as_ref() == "compute@1.transform"
                && t.correlation_id.as_deref() == Some("corr-42")
                && matches!(t.outcome, Outcome::Ok)
                && t.variant_sha256.as_deref() == Some(expected_worker_sha.as_str())),
            "{rec:?}"
        );
    }

    // 2. MethodIoSchema rejects malformed payload before reaching T3 worker
    let schema_err = app
        .root
        .call_iface_with(
            "compute@1",
            1,
            "transform",
            json!({ "wrong_field": 123 }),
            CallOptions::new(),
        )
        .await;
    assert!(
        schema_err.is_err(),
        "expected MethodIoSchema to reject bad input"
    );

    // 3. Hot-update volatile_paths (`max_value_bytes` 64 -> 5) without restarting App or losing kv@1
    policy_plugin
        .apply_volatile(&app.root, &[("max_value_bytes".to_string(), json!(5))])
        .expect("apply_volatile");
    let rejected = app
        .root
        .call_iface_with(
            "gateway@1",
            1,
            "handle",
            json!(["corr-43", "k2", "too_long_now"]),
            CallOptions::new(),
        )
        .await;
    assert!(
        rejected.is_err(),
        "expected tightened policy limit to reject"
    );
    // Existing kv@1 state survives hot config update
    let still_there = app
        .root
        .call_iface_with("kv@1", 1, "get", json!(["k1"]), CallOptions::new())
        .await
        .expect("kv get after volatile");
    assert_eq!(still_there, json!("CORDIS HOST"));

    // 4. T3 worker crash isolation & transparent lazy restart on next call
    let crash_res = app
        .root
        .call_iface_with("compute@1", 1, "crash", json!({}), CallOptions::new())
        .await;
    assert!(crash_res.is_err(), "crashing worker must surface error");
    let recovered = app
        .root
        .call_iface_with(
            "compute@1",
            1,
            "transform",
            json!({ "text": "restarted" }),
            CallOptions::new(),
        )
        .await
        .expect("compute@1 must lazy-restart after crash");
    assert_eq!(recovered["transformed"], "RESTARTED");

    app.close().await;
}
