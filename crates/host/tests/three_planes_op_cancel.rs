//! 平面 3 跨 ABI 主动取消回归（`OP_CANCEL`）：
//! - 值调用显式 `CallOptions::with_cancel` 与 Future Drop-to-Cancel 均触发 `OP_CANCEL`；
//! - 沉默流（无推块、无 credit 等待）被 drop 时走 `drain_dispatch_tree`：触发 `OP_CANCEL` 并级联取消子派发；
//! - 流式显式 `CallOptions::with_cancel` 未 drop 前即可取消并触发 `OP_CANCEL`；
//! - 旧 T2 插件对 `OP_CANCEL` 返回 `STATUS_UNSUPPORTED` 时静默降级。

use cordis_abi::sdk::{build_plugin_with_capabilities, AsyncIfaceFn, AsyncReply, Ctx as AbiCtx};
use cordis_abi::{
    Blob, Out, ERROR_FORMAT_V1, OP_APPLY, OP_CALLBACK, OP_CANCEL, OP_DISPOSE, STATUS_OK,
    STATUS_PENDING, STATUS_UNSUPPORTED,
};
use cordis_core::{
    plugin_fn, App, BoxFuture, CallContext, CallOptions, CancelToken, Config,
    ErrorPayload as CoreErrorPayload, ExternService, Inject, Result,
};
use cordis_host::{
    apply_via_with_error_format, dispatches_len, host_api, pending_len, streams_len,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

#[tokio::test]
async fn plane3_t2_op_cancel_value_silent_stream_and_child_cascade() {
    let cancel_log: Arc<Mutex<Vec<(u64, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let child_abort_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let handle_slot: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let entered = Arc::new(Notify::new());

    let cancel_log_for_apply = cancel_log.clone();
    let child_abort_for_apply = child_abort_log.clone();
    let handle_for_apply = handle_slot.clone();
    let entered_for_apply = entered.clone();

    let desc = build_plugin_with_capabilities(
        "t2-cancellable",
        &[],
        &[],
        &[],
        &["t2-worker@1"],
        None,
        Some("1.0.0"),
        move |ctx: &AbiCtx, _cfg: Value| {
            *handle_for_apply.lock().unwrap() = Some(ctx.handle());
            let mut methods: Vec<(&'static str, AsyncIfaceFn)> = Vec::new();

            let log1 = cancel_log_for_apply.clone();
            let ent1 = entered_for_apply.clone();
            let ctx1 = *ctx;
            methods.push((
                "hang_value",
                Arc::new(move |_args, _meta, dispatch_id| {
                    let log = log1.clone();
                    ctx1.on_cancel(dispatch_id, move |err| {
                        log.lock().unwrap().push((dispatch_id, err.code));
                    })?;
                    ent1.notify_one();
                    Ok(AsyncReply::Pending)
                }),
            ));

            let log2 = cancel_log_for_apply.clone();
            let child_log = child_abort_for_apply.clone();
            let ent2 = entered_for_apply.clone();
            let ctx2 = *ctx;
            methods.push((
                "silent_stream",
                Arc::new(move |args, _meta, dispatch_id| {
                    let log = log2.clone();
                    ctx2.on_cancel(dispatch_id, move |err| {
                        log.lock().unwrap().push((dispatch_id, err.code));
                    })?;
                    if args.get("with_child").and_then(Value::as_bool) == Some(true) {
                        let child_log = child_log.clone();
                        ctx2.call_iface_detailed("hang-t1@1", 1, "hang", json!({}), move |res| {
                            if let Err(err) = res {
                                child_log.lock().unwrap().push(err.code);
                            }
                        })?;
                    }
                    ent2.notify_one();
                    Ok(AsyncReply::Pending)
                }),
            ));

            ctx.provide_iface_async("t2-worker@1", 1, methods)?;
            Ok(())
        },
    );

    let t1_child_cancelled = Arc::new(AtomicBool::new(false));
    struct HangT1(Arc<AtomicBool>);
    impl ExternService for HangT1 {
        fn service(&self) -> &str {
            "hang-t1@1"
        }
        fn version(&self) -> u32 {
            1
        }
        fn methods(&self) -> Vec<String> {
            vec!["hang".into()]
        }
        fn call(&self, ctx: CallContext, _m: String, _a: Config) -> BoxFuture<Result<Config>> {
            let flag = self.0.clone();
            Box::pin(async move {
                let token = ctx.cancel().clone();
                tokio::spawn(async move {
                    token.cancelled().await;
                    flag.store(true, Ordering::SeqCst);
                });
                std::future::pending::<Result<Config>>().await
            })
        }
    }

    let app = App::new();
    app.root
        .provide_iface("hang-t1@1", Arc::new(HangT1(t1_child_cancelled.clone())))
        .unwrap();

    unsafe {
        ((*desc).attach)(host_api());
    }
    let call_fn = unsafe { (*desc).call };
    let error_format = unsafe { cordis_abi::PluginDesc::error_format_at(desc) };
    let plugin = plugin_fn("t2-cancellable", Inject::default(), move |ctx, cfg| {
        apply_via_with_error_format(call_fn, ctx, cfg, "t2-cancellable", error_format)
    });
    let fiber = app.plugin(plugin, Config::Null).await.unwrap();
    assert_eq!(fiber.state(), cordis_core::FiberState::Active);
    let handle = handle_slot.lock().unwrap().unwrap();

    // Case A: call_iface_with 显式 CancelToken → T2 收到 OP_CANCEL
    let tok = CancelToken::new();
    let call_task = tokio::spawn({
        let root = app.root.clone();
        let tok = tok.clone();
        async move {
            root.call_iface_with(
                "t2-worker@1",
                1,
                "hang_value",
                json!({}),
                CallOptions::new().with_cancel(tok),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .unwrap();
    assert_eq!(pending_len(handle), 1);
    tok.cancel();
    let err = tokio::time::timeout(Duration::from_secs(1), call_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<CoreErrorPayload>().unwrap().code,
        "host_cancel"
    );
    assert_eq!(pending_len(handle), 0);
    assert_eq!(cancel_log.lock().unwrap().len(), 1);
    assert_eq!(cancel_log.lock().unwrap()[0].1, "host_cancel");

    // Case B: call_iface Future Drop-to-Cancel → T2 收到 OP_CANCEL
    {
        let mut fut = app
            .root
            .call_iface("t2-worker@1", 1, "hang_value", json!({}));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pending_len(handle), 1);
        drop(fut);
    }
    assert_eq!(pending_len(handle), 0);
    assert_eq!(cancel_log.lock().unwrap().len(), 2);
    assert_eq!(cancel_log.lock().unwrap()[1].1, "host_cancel");

    // Case C: 沉默流（无任何推送与 credit 等待）+ 子出站派发 → drop(stream) 立刻发 OP_CANCEL 并级联取消子派发
    let stream = app
        .root
        .call_iface_stream(
            "t2-worker@1",
            1,
            "silent_stream",
            json!({ "with_child": true }),
        )
        .unwrap();
    assert_eq!(streams_len(handle), 1);
    assert_eq!(dispatches_len(handle), 2, "应包含流记录 + 子出站记录");
    drop(stream);
    assert_eq!(streams_len(handle), 0);
    assert_eq!(
        dispatches_len(handle),
        0,
        "放弃流必须通过 drain_dispatch_tree 级联摘除全部后代派发"
    );
    assert_eq!(cancel_log.lock().unwrap().len(), 3);
    assert_eq!(cancel_log.lock().unwrap()[2].1, "host_cancel");
    assert_eq!(
        *child_abort_log.lock().unwrap(),
        vec!["host_cancel".to_string()],
        "子出站派发必须收到级联取消"
    );
    for _ in 0..100 {
        if t1_child_cancelled.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        t1_child_cancelled.load(Ordering::SeqCst),
        "级联取消必须向下游 T1 提供者传播 CallContext::cancel()"
    );

    // Case D: call_iface_stream_with 显式 CancelToken（未 drop stream 前取消）→ 立刻失败收流 + 发 OP_CANCEL
    let stream_tok = CancelToken::new();
    let mut stream = app
        .root
        .call_iface_stream_with(
            "t2-worker@1",
            1,
            "silent_stream",
            json!({ "with_child": false }),
            CallOptions::new().with_cancel(stream_tok.clone()),
        )
        .unwrap();
    assert_eq!(streams_len(handle), 1);
    stream_tok.cancel();
    let err = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<CoreErrorPayload>().unwrap().code,
        "host_cancel"
    );
    assert_eq!(streams_len(handle), 0);
    assert_eq!(cancel_log.lock().unwrap().len(), 4);
    assert_eq!(cancel_log.lock().unwrap()[3].1, "host_cancel");

    app.close().await;
}

#[tokio::test]
async fn plane3_legacy_t2_plugin_unsupported_op_cancel_degrades_silently() {
    static CANCEL_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn legacy_entry(
        handle: u64,
        op: u32,
        _a: Blob,
        _b: Blob,
        _out: *mut Out,
    ) -> i32 {
        match op {
            OP_APPLY => {
                let mut raw = [0u8; 256];
                let mut probe = Out {
                    ptr: raw.as_mut_ptr(),
                    cap: raw.len(),
                    len: 0,
                };
                (host_api().ctx_provide_iface.unwrap())(
                    handle,
                    Blob::new(b"legacy@1"),
                    1,
                    Blob::new(br#"["hang"]"#),
                    1,
                    &mut probe,
                )
            }
            OP_CALLBACK => STATUS_PENDING,
            OP_DISPOSE => STATUS_OK,
            OP_CANCEL => {
                CANCEL_CALLS.fetch_add(1, Ordering::SeqCst);
                STATUS_UNSUPPORTED
            }
            _ => STATUS_UNSUPPORTED,
        }
    }

    let app = App::new();
    let plugin = plugin_fn("legacy", Inject::default(), |ctx, cfg| {
        apply_via_with_error_format(legacy_entry, ctx, cfg, "legacy", ERROR_FORMAT_V1)
    });
    app.plugin(plugin, Config::Null).await.unwrap();

    let token = CancelToken::new();
    let task = tokio::spawn({
        let root = app.root.clone();
        let token = token.clone();
        async move {
            root.call_iface_with(
                "legacy@1",
                1,
                "hang",
                json!({}),
                CallOptions::new().with_cancel(token),
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    token.cancel();
    let err = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<CoreErrorPayload>().unwrap().code,
        "host_cancel"
    );
    assert_eq!(
        CANCEL_CALLS.load(Ordering::SeqCst),
        1,
        "旧插件应收到 OP_CANCEL 并以 STATUS_UNSUPPORTED 静默降级"
    );
    app.close().await;
}
