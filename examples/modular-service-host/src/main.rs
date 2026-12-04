use cordis_core::{App, CallOptions};
use modular_service_host::{compute_process_plugin, GatewayPlugin, KvPlugin, PolicyPlugin};
use serde_json::json;
use std::sync::Arc;

#[tokio::main]
async fn main() {
    let exe = std::env::current_exe().expect("current_exe");
    let worker_name = if cfg!(windows) {
        "modular-compute-worker.exe"
    } else {
        "modular-compute-worker"
    };
    let worker_path = exe.parent().expect("bin dir").join(worker_name);

    let app = App::new();
    app.plugin(Arc::new(KvPlugin), json!({})).await.expect("kv");
    app.plugin(
        Arc::new(PolicyPlugin::new()),
        json!({ "max_value_bytes": 64 }),
    )
    .await
    .expect("policy");
    app.plugin(Arc::new(compute_process_plugin(worker_path)), json!({}))
        .await
        .expect("compute");
    app.plugin(Arc::new(GatewayPlugin), json!({}))
        .await
        .expect("gateway");

    let reply = app
        .root
        .call_iface_with(
            "gateway@1",
            1,
            "handle",
            json!(["req-1", "greeting", "hello modular host"]),
            CallOptions::new(),
        )
        .await
        .expect("gateway@1::handle");
    println!("gateway reply: {reply}");
    app.close().await;
}
