//! 三平面底座回归测试（Core 层）：
//! - 平面 1：声明式 `Plugin::optional_inject` / `with_optional_inject` / `VolatilePlugin` 透传；
//! - 平面 2：T1 `TraceSink` 保留结构化 `ErrorPayload.code`（含 `fail_error` / `fail_after_drain` 被消费者 `.take()` 后不丢失）；
//! - 平面 3：`CallContext` / `CallOptions`（显式取消、调前短路 `not_executed`、Drop-to-Cancel、优雅卸载期不被误取消）。

use cordis_core::{
    declare_volatile, plugin_fn, with_optional_inject, App, BoxFuture, CallContext, CallOptions,
    CancelToken, Config, Ctx, Disposable, ErrorPayload, ExternService, FiberState, Inject, Outcome,
    Result, StreamError, StreamErrorKind, StreamSink, TraceRecord, TraceSink,
};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

struct TraceCollector(Arc<Mutex<Vec<TraceRecord>>>);
impl TraceSink for TraceCollector {
    fn record(&self, record: TraceRecord) {
        self.0.lock().unwrap().push(record);
    }
}

struct EchoSvc {
    calls: Arc<AtomicUsize>,
}

impl ExternService for EchoSvc {
    fn service(&self) -> &str {
        "tools@1"
    }
    fn version(&self) -> u32 {
        1
    }
    fn methods(&self) -> Vec<String> {
        vec!["ping".into()]
    }
    fn call(&self, _ctx: CallContext, _method: String, args: Config) -> BoxFuture<Result<Config>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(json!({ "echo": args })) })
    }
}

#[tokio::test]
async fn plane1_declarative_optional_inject_and_volatile_forwarding() {
    let app = App::new();
    let captured_ctx: Arc<Mutex<Option<Ctx>>> = Arc::new(Mutex::new(None));
    let cap = captured_ctx.clone();
    // 同名键既在 required 又在 optional 时 required 优先；单独的 optional 键不阻塞激活。
    let base = plugin_fn("engine", Inject::of(&["req@1"]), move |ctx: Ctx, _cfg| {
        let cap = cap.clone();
        Box::pin(async move {
            *cap.lock().unwrap() = Some(ctx);
            Ok(())
        })
    });
    let plugin = declare_volatile(
        with_optional_inject(base, vec!["tools@1".into(), "req@1".into()]),
        &["model"],
    );
    assert_eq!(
        plugin.optional_inject(),
        vec!["tools@1".to_string(), "req@1".to_string()],
        "VolatilePlugin 必须透传 optional_inject()"
    );

    // 先提供 req@1，不提供 tools@1
    app.root
        .provide("req@1", cordis_core::Dyn::new(1u32))
        .unwrap();
    let fiber = app.plugin(plugin, json!({ "model": "v1" })).await.unwrap();
    assert_eq!(
        fiber.state(),
        FiberState::Active,
        "缺失可选依赖 tools@1 时不得阻塞激活"
    );
    assert!(fiber.declares_inject("req@1"));
    assert!(
        !fiber.declares_optional_inject("req@1"),
        "required 必须覆盖同名 optional"
    );
    assert!(fiber.declares_optional_inject("tools@1"));
    assert_eq!(fiber.optional_inject_names(), vec!["tools@1".to_string()]);

    let ctx = captured_ctx.lock().unwrap().clone().unwrap();
    assert!(
        ctx.call_iface("tools@1", 1, "ping", json!({}))
            .await
            .is_err(),
        "可选依赖未就绪时调用应报 Inactive"
    );

    // 运行期补上 tools@1 后，无需重挂 engine 即可直接调用
    let calls = Arc::new(AtomicUsize::new(0));
    let tools_fiber = app
        .plugin(
            plugin_fn("tools-provider", Inject::default(), {
                let calls = calls.clone();
                move |ctx: Ctx, _cfg| {
                    let calls = calls.clone();
                    Box::pin(async move {
                        ctx.provide_iface("tools@1", Arc::new(EchoSvc { calls }))?;
                        Ok(())
                    })
                }
            }),
            Config::Null,
        )
        .await
        .unwrap();
    let out = ctx
        .call_iface("tools@1", 1, "ping", json!({"ok": true}))
        .await
        .expect("可选依赖上线后必须可调用");
    assert_eq!(out, json!({ "echo": { "ok": true } }));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    tools_fiber.dispose().await;
    assert_eq!(
        fiber.state(),
        FiberState::Active,
        "可选依赖下线不应拖垮消费方"
    );
    app.close().await;
}

#[tokio::test]
async fn plane2_t1_trace_preserves_error_payload_codes_across_value_and_stream() {
    struct StructuredErrSvc {
        consumer_read_gate: Arc<Notify>,
    }

    impl ExternService for StructuredErrSvc {
        fn service(&self) -> &str {
            "provider@1"
        }
        fn version(&self) -> u32 {
            1
        }
        fn methods(&self) -> Vec<String> {
            vec![
                "rate_limit".into(),
                "sync_stream_err".into(),
                "async_stream_err".into(),
                "fail_error_after_take".into(),
                "fail_after_drain".into(),
            ]
        }
        fn trace_native_calls(&self) -> bool {
            true
        }
        fn call(
            &self,
            _ctx: CallContext,
            _method: String,
            _args: Config,
        ) -> BoxFuture<Result<Config>> {
            Box::pin(async {
                Err(Box::new(
                    ErrorPayload::new("上游限流")
                        .with_code("provider.rate_limited")
                        .with_category("business"),
                ) as cordis_core::Error)
            })
        }
        fn call_stream(
            &self,
            _ctx: CallContext,
            method: String,
            _args: Config,
            sink: StreamSink,
        ) -> BoxFuture<Result<()>> {
            let gate = self.consumer_read_gate.clone();
            match method.as_str() {
                "sync_stream_err" => Box::pin(async {
                    Err(
                        Box::new(ErrorPayload::new("非法参数").with_code("engine.bad_request"))
                            as cordis_core::Error,
                    )
                }),
                "async_stream_err" => Box::pin(async {
                    tokio::task::yield_now().await;
                    Err(
                        Box::new(ErrorPayload::new("会话正忙").with_code("engine.session_busy"))
                            as cordis_core::Error,
                    )
                }),
                "fail_error_after_take" => Box::pin(async move {
                    tokio::task::yield_now().await;
                    sink.fail_error(
                        ErrorPayload::new("流中途限流").with_code("provider.rate_limited"),
                    );
                    // 等消费者先调用 `stream.next().await` 把 `fault.error` `.take()` 走，
                    // 再让流任务自然返回 Ok(()) 写 TraceRecord，证明错误码不会被 .take() 抹掉。
                    gate.notified().await;
                    Ok(())
                }),
                "fail_after_drain" => Box::pin(async move {
                    tokio::task::yield_now().await;
                    let _ = sink.send(json!("chunk-1")).await;
                    sink.fail_after_drain(
                        ErrorPayload::new("尾部重置").with_code("provider.mid_stream_reset"),
                    );
                    gate.notified().await;
                    Ok(())
                }),
                _ => Box::pin(async { Ok(()) }),
            }
        }
    }

    let app = App::new();
    let traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(TraceCollector(traces.clone()))));
    let gate = Arc::new(Notify::new());
    app.root
        .provide_iface(
            "provider@1",
            Arc::new(StructuredErrSvc {
                consumer_read_gate: gate.clone(),
            }),
        )
        .unwrap();

    // 1. call_iface
    let err = app
        .root
        .call_iface("provider@1", 1, "rate_limit", json!({}))
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<ErrorPayload>().unwrap().code,
        "provider.rate_limited"
    );

    // 2. call_iface_stream 同步 Ready(Err)
    let err = app
        .root
        .call_iface_stream("provider@1", 1, "sync_stream_err", json!({}))
        .err()
        .expect("同步流错误");
    assert_eq!(
        err.downcast_ref::<ErrorPayload>().unwrap().code,
        "engine.bad_request"
    );

    // 3. call_iface_stream 异步 Err
    let mut s = app
        .root
        .call_iface_stream("provider@1", 1, "async_stream_err", json!({}))
        .unwrap();
    let err = s.next().await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<ErrorPayload>().unwrap().code,
        "engine.session_busy"
    );

    // 4. sink.fail_error 在消费者先 .take() 后仍保留精准错误码
    let mut s = app
        .root
        .call_iface_stream("provider@1", 1, "fail_error_after_take", json!({}))
        .unwrap();
    let err = s.next().await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<ErrorPayload>().unwrap().code,
        "provider.rate_limited"
    );
    gate.notify_one();

    // 5. sink.fail_after_drain 排空缓冲并被消费者 .take() 后仍保留精准错误码
    let mut s = app
        .root
        .call_iface_stream("provider@1", 1, "fail_after_drain", json!({}))
        .unwrap();
    assert_eq!(s.next().await.unwrap(), Some(json!("chunk-1")));
    let err = s.next().await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<ErrorPayload>().unwrap().code,
        "provider.mid_stream_reset"
    );
    gate.notify_one();

    // 等后台流任务落完 5 条 trace
    for _ in 0..100 {
        if traces.lock().unwrap().len() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let recorded = traces.lock().unwrap().clone();
    let outcomes: Vec<(String, Outcome)> = recorded
        .iter()
        .map(|r| (r.name.to_string(), r.outcome.clone()))
        .collect();
    assert_eq!(
        outcomes,
        vec![
            (
                "provider@1.rate_limit".to_string(),
                Outcome::Err("provider.rate_limited".into())
            ),
            (
                "provider@1.sync_stream_err".to_string(),
                Outcome::Err("engine.bad_request".into())
            ),
            (
                "provider@1.async_stream_err".to_string(),
                Outcome::Err("engine.session_busy".into())
            ),
            (
                "provider@1.fail_error_after_take".to_string(),
                Outcome::Err("provider.rate_limited".into())
            ),
            (
                "provider@1.fail_after_drain".to_string(),
                Outcome::Err("provider.mid_stream_reset".into())
            ),
        ],
        "T1 TraceSink 必须完整保留全部 ErrorPayload.code：{outcomes:?}"
    );
    app.close().await;
}

#[tokio::test]
async fn plane3_t1_call_context_cancel_drop_and_graceful_teardown() {
    struct CancellableSvc {
        entered: Arc<Notify>,
        cancelled_observed: Arc<AtomicBool>,
        invocations: Arc<AtomicUsize>,
        teardown_saw_cancelled: Arc<Mutex<Option<bool>>>,
    }

    impl ExternService for CancellableSvc {
        fn service(&self) -> &str {
            "worker@1"
        }
        fn version(&self) -> u32 {
            1
        }
        fn methods(&self) -> Vec<String> {
            vec![
                "wait_cancel".into(),
                "spawn_bg".into(),
                "teardown_flush".into(),
                "stream_wait".into(),
            ]
        }
        fn trace_native_calls(&self) -> bool {
            true
        }
        fn call(
            &self,
            ctx: CallContext,
            method: String,
            _args: Config,
        ) -> BoxFuture<Result<Config>> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            let entered = self.entered.clone();
            let observed = self.cancelled_observed.clone();
            let teardown_flag = self.teardown_saw_cancelled.clone();
            match method.as_str() {
                "wait_cancel" => Box::pin(async move {
                    let token = ctx.cancel().clone();
                    entered.notify_one();
                    token.cancelled().await;
                    observed.store(true, Ordering::SeqCst);
                    Err(Box::new(
                        ErrorPayload::new("协作取消已生效")
                            .with_code("worker.cancelled")
                            .with_category("cancel"),
                    ) as cordis_core::Error)
                }),
                "spawn_bg" => Box::pin(async move {
                    // 模拟把取消令牌交给子进程/后台线程的场景：Future 被 drop 后后台仍须被唤醒
                    let token = ctx.cancel().clone();
                    let observed_bg = observed.clone();
                    tokio::spawn(async move {
                        token.cancelled().await;
                        observed_bg.store(true, Ordering::SeqCst);
                    });
                    entered.notify_one();
                    std::future::pending::<Result<Config>>().await
                }),
                "teardown_flush" => Box::pin(async move {
                    *teardown_flag.lock().unwrap() = Some(ctx.is_cancelled());
                    Ok(json!({ "flushed": true }))
                }),
                _ => Box::pin(async { Ok(Config::Null) }),
            }
        }
        fn call_stream(
            &self,
            ctx: CallContext,
            _method: String,
            _args: Config,
            _sink: StreamSink,
        ) -> BoxFuture<Result<()>> {
            let entered = self.entered.clone();
            let observed = self.cancelled_observed.clone();
            Box::pin(async move {
                let token = ctx.cancel().clone();
                entered.notify_one();
                token.cancelled().await;
                observed.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    let app = App::new();
    let traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(TraceCollector(traces.clone()))));

    let entered = Arc::new(Notify::new());
    let cancelled_observed = Arc::new(AtomicBool::new(false));
    let invocations = Arc::new(AtomicUsize::new(0));
    let teardown_saw_cancelled = Arc::new(Mutex::new(None));
    let svc = Arc::new(CancellableSvc {
        entered: entered.clone(),
        cancelled_observed: cancelled_observed.clone(),
        invocations: invocations.clone(),
        teardown_saw_cancelled: teardown_saw_cancelled.clone(),
    });
    let provider_fiber = app
        .plugin(
            plugin_fn("worker-provider", Inject::default(), {
                let svc = svc.clone();
                move |ctx: Ctx, _cfg| {
                    let svc = svc.clone();
                    Box::pin(async move {
                        ctx.provide_iface("worker@1", svc)?;
                        Ok(())
                    })
                }
            }),
            Config::Null,
        )
        .await
        .unwrap();

    // 1. 调前已取消短路：绝不执行提供者，返回 host_cancel + not_executed
    let pre_cancelled = CancelToken::already_cancelled();
    let err = app
        .root
        .call_iface_with(
            "worker@1",
            1,
            "wait_cancel",
            json!({}),
            CallOptions::new().with_cancel(pre_cancelled),
        )
        .await
        .unwrap_err();
    let payload = err.downcast_ref::<ErrorPayload>().expect("ErrorPayload");
    assert_eq!(payload.code, "host_cancel");
    assert_eq!(payload.category, "cancel");
    assert_eq!(payload.certainty, "not_executed");
    assert_eq!(
        invocations.load(Ordering::SeqCst),
        0,
        "调前取消不得进入提供者"
    );

    // 2. 调中显式取消唤醒 T1 提供者
    let token = CancelToken::new();
    let fut = app.root.call_iface_with(
        "worker@1",
        1,
        "wait_cancel",
        json!({}),
        CallOptions::new().with_cancel(token.clone()),
    );
    let handle = tokio::spawn(fut);
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .unwrap();
    token.cancel();
    let err = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<ErrorPayload>().unwrap().code,
        "worker.cancelled"
    );
    assert!(cancelled_observed.load(Ordering::SeqCst));

    // 3. Drop-to-Cancel：丢弃 Future 后同步唤醒后台持有 `ctx.cancel()` 的子任务
    cancelled_observed.store(false, Ordering::SeqCst);
    {
        let mut fut = app.root.call_iface("worker@1", 1, "spawn_bg", json!({}));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        drop(fut);
    }
    for _ in 0..100 {
        if cancelled_observed.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        cancelled_observed.load(Ordering::SeqCst),
        "Future 被丢弃后必须通过 Drop-to-Cancel 唤醒后台子任务"
    );

    // 4. call_iface_stream_with 显式取消
    cancelled_observed.store(false, Ordering::SeqCst);
    let stream_token = CancelToken::new();
    let mut stream = app
        .root
        .call_iface_stream_with(
            "worker@1",
            1,
            "stream_wait",
            json!({}),
            CallOptions::new().with_cancel(stream_token.clone()),
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .unwrap();
    stream_token.cancel();
    let err = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<StreamError>().unwrap().kind,
        StreamErrorKind::Cancelled
    );

    // 5. 优雅卸载期调用：依赖方在 Unloading disposer 内调提供者，不得被代次取消令牌误伤
    let consumer = app
        .plugin(
            plugin_fn(
                "worker-consumer",
                Inject::of(&["worker@1"]),
                |ctx: Ctx, _cfg| {
                    Box::pin(async move {
                        let ctx_for_dispose = ctx.clone();
                        ctx.effect(move |_| {
                            Disposable::new(move || {
                                Box::pin(async move {
                                    let out = ctx_for_dispose
                                        .call_iface("worker@1", 1, "teardown_flush", json!({}))
                                        .await
                                        .expect("优雅卸载期调用提供者必须成功");
                                    assert_eq!(out, json!({ "flushed": true }));
                                })
                            })
                        });
                        Ok(())
                    })
                },
            ),
            Config::Null,
        )
        .await
        .unwrap();
    assert_eq!(consumer.state(), FiberState::Active);

    provider_fiber.dispose().await;
    assert_eq!(
        *teardown_saw_cancelled.lock().unwrap(),
        Some(false),
        "Unloading 清理期发起的调用不得被代次令牌误标记为已取消"
    );

    app.close().await;
}
