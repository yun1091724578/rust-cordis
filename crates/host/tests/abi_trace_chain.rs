//! 服务调用链的逐跳记录（ADR 0009）。
//!
//! 夹具是三个 ABI 形状插件：`consumer` → `mid@1` → `leaf@1`。中间一跳在自己的
//! `OP_CALLBACK` 里再发起一次 `ctx_call_iface`，于是宿主必须在同一条调用链上
//! 产出两条记录，并把第二条的 `parent_call_id` 挂到第一条的 `call_id` 上。
//!
//! 夹具铁律：fake `CallFn` 内禁止 assert，结局只记进 static `Mutex`。

use cordis_abi::{Blob, Out, OP_APPLY, OP_CALLBACK, OP_DISPOSE, STATUS_OK, STATUS_UNSUPPORTED};
use cordis_core::{App, Config, Ctx, FiberState, Inject, Outcome, Plugin, TraceRecord, TraceSink};
use cordis_host::{apply_via_with_error_format, host_api};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

static CONSUMER_OUT: Mutex<String> = Mutex::new(String::new());
static LEAF_CALLS: Mutex<u64> = Mutex::new(0);

struct Collector(Arc<Mutex<Vec<TraceRecord>>>);

impl TraceSink for Collector {
    fn record(&self, record: TraceRecord) {
        self.0.lock().unwrap().push(record);
    }
}

/// 给 `ctx_provide_iface` / `ctx_call_iface` 用的临时输出槽。
fn scratch_out(buffer: &mut [u8]) -> Out {
    Out {
        ptr: buffer.as_mut_ptr(),
        cap: buffer.len(),
        len: 0,
    }
}

unsafe extern "C" fn leaf_call(handle: u64, op: u32, _a: Blob, _b: Blob, out: *mut Out) -> i32 {
    match op {
        OP_APPLY => {
            let Some(provide) = host_api().ctx_provide_iface else {
                return STATUS_UNSUPPORTED;
            };
            let mut buffer = [0u8; 256];
            let mut slot = scratch_out(&mut buffer);
            let status = provide(
                handle,
                Blob::new(b"leaf@1"),
                1,
                Blob::new(br#"["run"]"#),
                2,
                &mut slot,
            );
            if status != STATUS_OK {
                return status;
            }
            (*out).write(b"")
        }
        OP_CALLBACK => {
            *LEAF_CALLS.lock().unwrap() += 1;
            (*out).write(br#"{"ret":{"from":"leaf"}}"#)
        }
        OP_DISPOSE => (*out).write(b""),
        _ => STATUS_UNSUPPORTED,
    }
}

unsafe extern "C" fn mid_call(handle: u64, op: u32, a: Blob, _b: Blob, out: *mut Out) -> i32 {
    match op {
        OP_APPLY => {
            let Some(provide) = host_api().ctx_provide_iface else {
                return STATUS_UNSUPPORTED;
            };
            let mut buffer = [0u8; 256];
            let mut slot = scratch_out(&mut buffer);
            let status = provide(
                handle,
                Blob::new(b"mid@1"),
                1,
                Blob::new(br#"["run"]"#),
                1,
                &mut slot,
            );
            if status != STATUS_OK {
                return status;
            }
            (*out).write(b"")
        }
        OP_CALLBACK => {
            let payload: Value = serde_json::from_slice(a.as_bytes()).unwrap_or(Value::Null);
            let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
            if method != "run" {
                return STATUS_UNSUPPORTED;
            }
            let Some(call) = host_api().ctx_call_iface else {
                return STATUS_UNSUPPORTED;
            };
            let mut buffer = [0u8; 1024];
            let mut slot = scratch_out(&mut buffer);
            let status = call(
                handle,
                Blob::new(b"leaf@1"),
                1,
                Blob::new(b"run"),
                Blob::new(b"[]"),
                0,
                &mut slot,
            );
            if status != STATUS_OK {
                return status;
            }
            let text = String::from_utf8_lossy(&buffer[..slot.len]).into_owned();
            let reply: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if reply.get("pending").and_then(Value::as_bool) != Some(false) {
                // 本用例只走同步路径：中间层挂起不在归因范围里。
                return STATUS_UNSUPPORTED;
            }
            let leaf = reply.get("result").cloned().unwrap_or(Value::Null);
            let text = json!({ "ret": { "from": "mid", "leaf": leaf } }).to_string();
            (*out).write(text.as_bytes())
        }
        OP_DISPOSE => (*out).write(b""),
        _ => STATUS_UNSUPPORTED,
    }
}

unsafe extern "C" fn consumer_call(handle: u64, op: u32, _a: Blob, _b: Blob, out: *mut Out) -> i32 {
    match op {
        OP_APPLY => {
            let Some(call) = host_api().ctx_call_iface else {
                return STATUS_UNSUPPORTED;
            };
            let mut buffer = [0u8; 1024];
            let mut slot = scratch_out(&mut buffer);
            let status = call(
                handle,
                Blob::new(b"mid@1"),
                1,
                Blob::new(b"run"),
                Blob::new(b"[]"),
                0,
                &mut slot,
            );
            if status != STATUS_OK {
                return status;
            }
            *CONSUMER_OUT.lock().unwrap() =
                String::from_utf8_lossy(&buffer[..slot.len]).into_owned();
            (*out).write(b"")
        }
        OP_CALLBACK => (*out).write(b""),
        OP_DISPOSE => (*out).write(b""),
        _ => STATUS_UNSUPPORTED,
    }
}

fn abi_plugin(name: &'static str, inject: Inject, call: cordis_host::CallFn) -> Arc<dyn Plugin> {
    let key = cordis_core::unique_key(name);
    Arc::new(cordis_core::FnPlugin {
        name,
        key,
        inject,
        validator: None,
        f: Arc::new(move |ctx: Ctx, config: Config| {
            apply_via_with_error_format(call, ctx, config, name, cordis_abi::ERROR_FORMAT_V1)
        }),
    })
}

#[tokio::test]
async fn sync_chain_records_parent_links() {
    *CONSUMER_OUT.lock().unwrap() = String::new();
    *LEAF_CALLS.lock().unwrap() = 0;

    let app = App::new();
    let records = Arc::new(Mutex::new(Vec::new()));
    assert!(
        app.set_trace_sink(Arc::new(Collector(records.clone()))),
        "trace sink 只允许安装一次"
    );

    let leaf = app.root.plugin(
        abi_plugin("trace-leaf", Inject::default(), leaf_call),
        Config::Null,
    );
    leaf.settle().await;
    assert_eq!(leaf.state(), FiberState::Active, "leaf 必须装载成功");
    let mid = app.root.plugin(
        abi_plugin("trace-mid", Inject::of(&["leaf@1"]), mid_call),
        Config::Null,
    );
    mid.settle().await;
    assert_eq!(mid.state(), FiberState::Active, "mid 必须装载成功");
    let consumer = app.root.plugin(
        abi_plugin("trace-consumer", Inject::of(&["mid@1"]), consumer_call),
        Config::Null,
    );
    consumer.settle().await;
    assert_eq!(
        consumer.state(),
        FiberState::Active,
        "consumer 必须装载成功（apply 期的 iface 调用要能内联完成）"
    );

    let reply: Value =
        serde_json::from_str(CONSUMER_OUT.lock().unwrap().as_str()).expect("consumer 应拿到 JSON");
    assert_eq!(reply["pending"], false, "同步链必须内联完成：{reply}");
    assert_eq!(reply["result"]["from"], "mid");
    assert_eq!(reply["result"]["leaf"]["from"], "leaf");
    assert_eq!(*LEAF_CALLS.lock().unwrap(), 1, "叶子方法只应执行一次");

    {
        let records = records.lock().unwrap();
        assert_eq!(
            records.len(),
            2,
            "一次 A→B→C 链必须恰好两条记录：{records:?}"
        );
        let mid_record = records
            .iter()
            .find(|record| &*record.name == "mid@1.run")
            .expect("中间一跳必须有记录");
        let leaf_record = records
            .iter()
            .find(|record| &*record.name == "leaf@1.run")
            .expect("叶子一跳必须有记录");

        assert_eq!(mid_record.outcome, Outcome::Ok);
        assert_eq!(leaf_record.outcome, Outcome::Ok);
        assert_eq!(
            mid_record.parent_call_id, 0,
            "consumer 的调用点是 apply，没有父跳"
        );
        assert_eq!(
            leaf_record.parent_call_id, mid_record.call_id,
            "子调用的父必须是中间一跳的派发 id"
        );
        assert_ne!(mid_record.call_id, 0);
        assert_ne!(leaf_record.call_id, 0);
        assert_ne!(mid_record.call_id, leaf_record.call_id);
        assert_eq!(
            mid_record.caller_uid,
            consumer.uid(),
            "发起方是 consumer fiber"
        );
        assert_eq!(leaf_record.caller_uid, mid.uid(), "发起方是中间层 fiber");
        assert_eq!(mid_record.callee_uid, mid.uid());
        assert_eq!(&*mid_record.callee_plugin, "trace-mid");
        assert_eq!(leaf_record.callee_uid, leaf.uid());
        assert_eq!(&*leaf_record.callee_plugin, "trace-leaf");
    }

    consumer.dispose().await;
    mid.dispose().await;
    leaf.dispose().await;
}

struct T1BridgeService {
    ctx: Ctx,
}

impl cordis_core::ExternService for T1BridgeService {
    fn service(&self) -> &str {
        "t1_bridge"
    }

    fn version(&self) -> u32 {
        1
    }

    fn methods(&self) -> Vec<String> {
        vec!["call_t2".to_string()]
    }

    fn trace_native_calls(&self) -> bool {
        true
    }

    fn call(
        &self,
        _ctx: cordis_core::CallContext,
        _method: String,
        args: Config,
    ) -> cordis_core::BoxFuture<cordis_core::Result<Config>> {
        let ctx = self.ctx.clone();
        Box::pin(async move { ctx.call_iface("leaf@1", 1, "run", args).await })
    }
}

unsafe extern "C" fn t2_cross_leaf_call(
    handle: u64,
    op: u32,
    _a: Blob,
    _b: Blob,
    out: *mut Out,
) -> i32 {
    match op {
        OP_APPLY => {
            let Some(provide) = host_api().ctx_provide_iface else {
                return STATUS_UNSUPPORTED;
            };
            let mut buffer = [0u8; 256];
            let mut slot = scratch_out(&mut buffer);
            let status = provide(
                handle,
                Blob::new(b"leaf@1"),
                1,
                Blob::new(br#"["run"]"#),
                2,
                &mut slot,
            );
            if status != STATUS_OK {
                return status;
            }
            (*out).write(b"")
        }
        OP_CALLBACK => (*out).write(br#"{"ret":{"from":"leaf"}}"#),
        OP_DISPOSE => (*out).write(b""),
        _ => STATUS_UNSUPPORTED,
    }
}

#[tokio::test]
async fn t1_to_t2_inherits_span_tree_across_carriers() {
    let app = App::new();
    let records = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(Collector(records.clone()))));

    let leaf = app.root.plugin(
        abi_plugin("trace-leaf-cross", Inject::default(), t2_cross_leaf_call),
        Config::Null,
    );
    leaf.settle().await;
    assert_eq!(leaf.state(), FiberState::Active);

    let bridge = app.root.plugin(
        cordis_core::plugin_fn("t1-bridge", Inject::of(&["leaf@1"]), |ctx, _| {
            Box::pin(async move {
                let svc = Arc::new(T1BridgeService { ctx: ctx.clone() });
                ctx.provide(
                    "t1_bridge",
                    cordis_core::Dyn::shared(Arc::clone(&svc)).with_adapter(svc),
                )?;
                Ok(())
            })
        }),
        Config::Null,
    );
    bridge.settle().await;
    assert_eq!(bridge.state(), FiberState::Active);

    let out = app
        .root
        .call_iface("t1_bridge", 1, "call_t2", json!([]))
        .await
        .unwrap();
    assert_eq!(out["from"], "leaf");

    {
        let recs = records.lock().unwrap();
        let t1_rec = recs
            .iter()
            .find(|r| &*r.name == "t1_bridge.call_t2")
            .expect("T1 bridge record");
        let t2_rec = recs
            .iter()
            .find(|r| &*r.name == "leaf@1.run")
            .expect("T2 leaf record");
        assert_ne!(t1_rec.call_id, 0);
        assert_eq!(t1_rec.parent_call_id, 0);
        assert_eq!(
            t2_rec.parent_call_id, t1_rec.call_id,
            "T2 leaf must inherit T1 bridge call_id as parent_call_id"
        );
    }

    app.close().await;
}

unsafe extern "C" fn t2_stream_policy_leaf_call(
    handle: u64,
    op: u32,
    _a: Blob,
    _b: Blob,
    out: *mut Out,
) -> i32 {
    match op {
        OP_APPLY => {
            let Some(provide) = host_api().ctx_provide_iface else {
                return STATUS_UNSUPPORTED;
            };
            let mut buffer = [0u8; 256];
            let mut slot = scratch_out(&mut buffer);
            let status = provide(
                handle,
                Blob::new(b"leaf@1"),
                1,
                Blob::new(br#"["run","deny_me"]"#),
                2,
                &mut slot,
            );
            if status != STATUS_OK {
                return status;
            }
            (*out).write(b"")
        }
        OP_CALLBACK => (*out).write(br#"{"ret":{"from":"leaf"}}"#),
        OP_DISPOSE => (*out).write(b""),
        _ => STATUS_UNSUPPORTED,
    }
}

#[tokio::test]
async fn t2_stream_with_interceptor_has_exact_single_trace_for_allow_and_async_deny() {
    struct ConditionalAsyncInterceptor;
    impl cordis_core::CallInterceptor for ConditionalAsyncInterceptor {
        fn name(&self) -> &str {
            "t2_stream_policy"
        }

        fn before_call(
            &self,
            call: cordis_core::CallInvocation,
            _args: Config,
            _cancel: cordis_core::CancelToken,
        ) -> cordis_core::BoxFuture<
            std::result::Result<cordis_core::InterceptDecision, cordis_core::ErrorPayload>,
        > {
            Box::pin(async move {
                tokio::task::yield_now().await;
                if call.method.as_ref() == "deny_me" {
                    return Ok(cordis_core::InterceptDecision::Deny(
                        cordis_core::ErrorPayload::new("denied asynchronously")
                            .with_code("policy.denied")
                            .with_category("business")
                            .with_certainty("not_executed"),
                    ));
                }
                Ok(cordis_core::InterceptDecision::Allow)
            })
        }
    }

    let app = App::new();
    let records = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(Collector(records.clone()))));
    app.add_call_interceptor(Arc::new(ConditionalAsyncInterceptor));

    let leaf = app.root.plugin(
        abi_plugin(
            "trace-leaf-stream-policy",
            Inject::default(),
            t2_stream_policy_leaf_call,
        ),
        Config::Null,
    );
    leaf.settle().await;
    assert_eq!(leaf.state(), FiberState::Active);

    // 1. Allowed T2 call must emit exactly ONE TraceRecord (no duplicate between core and host).
    let item = app
        .root
        .call_iface("leaf@1", 1, "run", json!([]))
        .await
        .expect("allowed T2 call succeeds");
    assert_eq!(item["from"], "leaf");
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    {
        let recs = records.lock().unwrap();
        let matching: Vec<_> = recs.iter().filter(|r| &*r.name == "leaf@1.run").collect();
        assert_eq!(
            matching.len(),
            1,
            "allowed T2 call with interceptor must emit exactly 1 TraceRecord: {recs:?}"
        );
    }

    // 2. Asynchronously denied T2 stream must emit exactly ONE TraceRecord with `policy.denied`.
    let mut denied_stream = app
        .root
        .call_iface_stream("leaf@1", 1, "deny_me", json!([]))
        .expect("async deny returns stream");
    let err = denied_stream.next().await.unwrap_err();
    let payload = err
        .downcast_ref::<cordis_core::ErrorPayload>()
        .expect("ErrorPayload");
    assert_eq!(payload.code, "policy.denied");
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    {
        let recs = records.lock().unwrap();
        let matching: Vec<_> = recs
            .iter()
            .filter(|r| &*r.name == "leaf@1.deny_me")
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "async denied T2 stream must emit exactly 1 TraceRecord: {recs:?}"
        );
        assert_eq!(
            matching[0].outcome,
            cordis_core::Outcome::Err("policy.denied".into())
        );
    }

    app.close().await;
}
