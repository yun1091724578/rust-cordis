//! 平面 2 & 平面 3 反向跨载体回归（T2 消费方 → T1 提供方）：
//! - T1 返回的 `cordis_core::ErrorPayload` 经单一 `TypeId` 无损送达 T2 `call_iface_detailed`；
//! - T2 `call_iface_detailed_abortable` 返回 `dispatch_id`，配合 `ctx.abort(dispatch_id)`
//!   立即唤醒下游 T1 提供方的 `CallContext::cancel()` 并以 `host_cancel` 结算出站续延。

use cordis_abi::sdk::{build_plugin_with_capabilities, Ctx as AbiCtx};
use cordis_abi::ErrorPayload as AbiErrorPayload;
use cordis_core::{
    plugin_fn, App, BoxFuture, CallContext, Config, ErrorPayload as CoreErrorPayload,
    ExternService, Inject, Result,
};
use cordis_host::{apply_via_with_error_format, host_api};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[tokio::test]
async fn plane3_t2_call_iface_abortable_cancels_t1_provider_and_preserves_error_payload() {
    let t1_cancelled = Arc::new(AtomicBool::new(false));
    let abort_result: Arc<Mutex<Option<AbiErrorPayload>>> = Arc::new(Mutex::new(None));
    let detailed_result: Arc<Mutex<Option<AbiErrorPayload>>> = Arc::new(Mutex::new(None));

    struct T1Target {
        cancelled: Arc<AtomicBool>,
    }
    impl ExternService for T1Target {
        fn service(&self) -> &str {
            "t1-target@1"
        }
        fn version(&self) -> u32 {
            1
        }
        fn methods(&self) -> Vec<String> {
            vec!["hang".into(), "fail_structured".into()]
        }
        fn call(
            &self,
            ctx: CallContext,
            method: String,
            _args: Config,
        ) -> BoxFuture<Result<Config>> {
            let cancelled = self.cancelled.clone();
            match method.as_str() {
                "hang" => Box::pin(async move {
                    let tok = ctx.cancel().clone();
                    tokio::spawn(async move {
                        tok.cancelled().await;
                        cancelled.store(true, Ordering::SeqCst);
                    });
                    std::future::pending::<Result<Config>>().await
                }),
                "fail_structured" => Box::pin(async {
                    Err(Box::new(
                        CoreErrorPayload::new("业务拒绝")
                            .with_code("provider.rate_limited")
                            .with_category("business")
                            .with_certainty("not_executed"),
                    ) as cordis_core::Error)
                }),
                _ => Box::pin(async { Ok(Config::Null) }),
            }
        }
    }

    let app = App::new();
    app.root
        .provide_iface(
            "t1-target@1",
            Arc::new(T1Target {
                cancelled: t1_cancelled.clone(),
            }),
        )
        .unwrap();

    let abort_slot = abort_result.clone();
    let detailed_slot = detailed_result.clone();
    let desc = build_plugin_with_capabilities(
        "t2-consumer",
        &[],
        &[],
        &[],
        &[],
        None,
        None,
        move |ctx: &AbiCtx, _cfg: Value| {
            let detailed_slot = detailed_slot.clone();
            ctx.call_iface_detailed("t1-target@1", 1, "fail_structured", json!({}), move |res| {
                if let Err(err) = res {
                    *detailed_slot.lock().unwrap() = Some(err);
                }
            })?;

            let abort_slot = abort_slot.clone();
            let dispatch_id = ctx.call_iface_detailed_abortable(
                "t1-target@1",
                1,
                "hang",
                json!({}),
                move |res| {
                    if let Err(err) = res {
                        *abort_slot.lock().unwrap() = Some(err);
                    }
                },
            )?;
            ctx.abort(dispatch_id)?;
            Ok(())
        },
    );

    unsafe {
        ((*desc).attach)(host_api());
    }
    let call_fn = unsafe { (*desc).call };
    let error_format = unsafe { cordis_abi::PluginDesc::error_format_at(desc) };
    let plugin = plugin_fn("t2-consumer", Inject::default(), move |ctx, cfg| {
        apply_via_with_error_format(call_fn, ctx, cfg, "t2-consumer", error_format)
    });
    app.plugin(plugin, Config::Null).await.unwrap();

    let detailed = detailed_result
        .lock()
        .unwrap()
        .clone()
        .expect("T2 call_iface_detailed 必须收到 T1 的 ErrorPayload");
    assert_eq!(detailed.code, "provider.rate_limited");
    assert_eq!(detailed.category, "business");
    assert_eq!(detailed.certainty, "not_executed");

    let aborted = abort_result
        .lock()
        .unwrap()
        .clone()
        .expect("ctx.abort 必须结算 T2 出站续延");
    assert_eq!(aborted.code, "host_cancel");

    for _ in 0..100 {
        if t1_cancelled.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        t1_cancelled.load(Ordering::SeqCst),
        "T2 ctx.abort(dispatch_id) 必须唤醒下游 T1 提供者的 CallContext::cancel()"
    );
    app.close().await;
}
