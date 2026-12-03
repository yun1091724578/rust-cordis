//! 三平面底座回归测试（SDK & 过程宏层）：
//! - 平面 1：`#[cordis::plugin(inject(...), optional_inject(...))]` 声明式可选依赖；
//! - 平面 2：`#[cordis::service]` 通过 autoref 专化保留 `ErrorPayload`、`std::error::Error`、
//!   `cordis::core::Error`，同时保持纯 `Display`（`String`）零破坏兼容。

use cordis::core::{App, Config, Ctx, Outcome, Plugin, TraceRecord, TraceSink};
use cordis::ErrorPayload;
use serde_json::json;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
struct CustomDomainError(&'static str);

impl std::fmt::Display for CustomDomainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "domain: {}", self.0)
    }
}

impl std::error::Error for CustomDomainError {}

#[cordis::service(name = "errsvc", version = 1)]
pub trait ErrSvc {
    async fn fail_payload(&self) -> Result<String, ErrorPayload>;
    async fn fail_std(&self) -> Result<String, CustomDomainError>;
    async fn fail_boxed(&self) -> Result<String, cordis::core::Error>;
    async fn fail_display(&self) -> Result<String, String>;
    async fn ok_echo(&self, v: String) -> Result<String, ErrorPayload>;
}

#[derive(Clone)]
struct ErrSvcImpl;

#[cordis::service_impl]
impl ErrSvc for ErrSvcImpl {
    async fn fail_payload(&self) -> Result<String, ErrorPayload> {
        Err(ErrorPayload::new("provider 限流")
            .with_code("provider.rate_limited")
            .with_category("business"))
    }

    async fn fail_std(&self) -> Result<String, CustomDomainError> {
        Err(CustomDomainError("bad_state"))
    }

    async fn fail_boxed(&self) -> Result<String, cordis::core::Error> {
        Err(
            Box::new(ErrorPayload::new("会话正忙").with_code("engine.session_busy"))
                as cordis::core::Error,
        )
    }

    async fn fail_display(&self) -> Result<String, String> {
        Err("plain display error".to_string())
    }

    async fn ok_echo(&self, v: String) -> Result<String, ErrorPayload> {
        Ok(format!("echo:{v}"))
    }
}

#[cordis::plugin(
    version = "0.2.0",
    inject("errsvc@1"),
    optional_inject("tools@1", "memory@1"),
    provision("engine@1")
)]
#[derive(Clone)]
struct EngineLikePlugin {
    seen_optional: Arc<Mutex<Vec<String>>>,
}

impl EngineLikePlugin {
    async fn apply(&self, ctx: Ctx, _config: Config) -> cordis::core::Result<()> {
        *self.seen_optional.lock().unwrap() = ctx.fiber().optional_inject_names();
        Ok(())
    }
}

struct TraceCollector(Arc<Mutex<Vec<TraceRecord>>>);
impl TraceSink for TraceCollector {
    fn record(&self, record: TraceRecord) {
        self.0.lock().unwrap().push(record);
    }
}

#[tokio::test]
async fn plugin_macro_emits_optional_inject_and_version_and_activates_without_optional() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let plugin = EngineLikePlugin {
        seen_optional: seen.clone(),
    };
    assert_eq!(plugin.version(), Some("0.2.0"));
    assert_eq!(
        plugin.optional_inject(),
        vec!["tools@1".to_string(), "memory@1".to_string()]
    );
    assert_eq!(plugin.provision(), vec!["engine@1".to_string()]);

    let app = App::new();
    ErrSvcService::provide(&app.root, Arc::new(ErrSvcImpl)).unwrap();
    let fiber = app.plugin(Arc::new(plugin), Config::Null).await.unwrap();
    assert_eq!(fiber.state(), cordis::core::FiberState::Active);
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["memory@1".to_string(), "tools@1".to_string()]
    );
    app.close().await;
}

#[tokio::test]
async fn service_macro_preserves_error_payload_std_error_boxed_error_and_display() {
    let app = App::new();
    let traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(TraceCollector(traces.clone()))));
    ErrSvcService::provide(&app.root, Arc::new(ErrSvcImpl)).unwrap();

    // 1. ErrorPayload 原样保留（可直接 downcast_ref 且分类码精确）
    let err = app
        .root
        .call_iface("errsvc@1", 1, "fail_payload", json!([]))
        .await
        .unwrap_err();
    let payload = err
        .downcast_ref::<ErrorPayload>()
        .expect("ErrorPayload 必须原样穿过 #[cordis::service] 适配器");
    assert_eq!(payload.code, "provider.rate_limited");
    assert_eq!(
        cordis::core::classify_error_code(err.as_ref(), "fallback"),
        "provider.rate_limited"
    );

    // 2. 自定义 std::error::Error 通过 source() 链保留具体类型
    let err = app
        .root
        .call_iface("errsvc@1", 1, "fail_std", json!([]))
        .await
        .unwrap_err();
    let source = err
        .source()
        .expect("std::error::Error 必须保留在 source() 链上");
    assert_eq!(
        source.downcast_ref::<CustomDomainError>(),
        Some(&CustomDomainError("bad_state"))
    );

    // 3. Box<dyn Error + Send + Sync> 中的 ErrorPayload 同样可穿透 source() 被识别
    let err = app
        .root
        .call_iface("errsvc@1", 1, "fail_boxed", json!([]))
        .await
        .unwrap_err();
    assert_eq!(
        cordis::core::classify_error_code(err.as_ref(), "fallback"),
        "engine.session_busy"
    );
    let converted = cordis::core::to_error_payload(err.as_ref());
    assert_eq!(converted.code, "engine.session_busy");

    // 4. 普通 String（仅 Display，不实现 std::error::Error）继续零破坏工作
    let err = app
        .root
        .call_iface("errsvc@1", 1, "fail_display", json!([]))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("plain display error"), "{err}");

    // 5. 正常调用
    let ok = app
        .root
        .call_iface("errsvc@1", 1, "ok_echo", json!(["hi"]))
        .await
        .unwrap();
    assert_eq!(ok, json!("echo:hi"));

    let _ = Outcome::Ok;
    app.close().await;
}

type MyCallCtx = cordis::CallContext;

#[cordis::service(
    name = "ctx_svc",
    version = 1,
    trace_native_calls = true,
    stream_window = 16
)]
pub trait CtxSvc {
    async fn inspect(&self, ctx: cordis::CallContext, tag: String) -> Result<Config, ErrorPayload>;
    async fn aliased(&self, prefix: String, #[ctx] c: MyCallCtx) -> Result<String, ErrorPayload>;
    async fn wait_cancel(&self, ctx: cordis::CallContext) -> Result<String, ErrorPayload>;
    #[stream]
    async fn chunks(
        &self,
        ctx: cordis::CallContext,
        count: u32,
        sink: cordis::core::StreamSink,
    ) -> Result<(), ErrorPayload>;
    #[stream]
    async fn single_chunk(&self, sink: cordis::core::StreamSink) -> Result<(), ErrorPayload>;
}

#[derive(Clone)]
struct CtxSvcImpl {
    entered_wait: Arc<tokio::sync::Notify>,
}

#[cordis::service_impl]
impl CtxSvc for CtxSvcImpl {
    async fn inspect(&self, ctx: cordis::CallContext, tag: String) -> Result<Config, ErrorPayload> {
        Ok(json!({
            "tag": tag,
            "meta": ctx.caller_meta().cloned(),
            "plugin": ctx.caller().plugin,
            "correlation_id": ctx.correlation_id(),
            "cancelled": ctx.is_cancelled(),
        }))
    }

    async fn aliased(&self, prefix: String, #[ctx] c: MyCallCtx) -> Result<String, ErrorPayload> {
        let cid = c.correlation_id().unwrap_or("none");
        Ok(format!("{prefix}:{cid}"))
    }

    async fn wait_cancel(&self, ctx: cordis::CallContext) -> Result<String, ErrorPayload> {
        self.entered_wait.notify_one();
        ctx.cancel().cancelled().await;
        Err(ErrorPayload::new("aborted in handler").with_code("svc.cancelled"))
    }

    async fn chunks(
        &self,
        ctx: cordis::CallContext,
        count: u32,
        sink: cordis::core::StreamSink,
    ) -> Result<(), ErrorPayload> {
        if count == 999 {
            return Err(ErrorPayload::new("bad chunk count").with_code("stream.bad_count"));
        }
        for i in 0..count {
            if ctx.is_cancelled() {
                sink.fail_error(
                    ErrorPayload::new("stream cancelled").with_code("stream.cancelled"),
                );
                return Ok(());
            }
            if !matches!(
                sink.send(json!({ "idx": i })).await,
                cordis::core::PushOutcome::Sent
            ) {
                return Ok(());
            }
        }
        sink.close();
        Ok(())
    }

    async fn single_chunk(&self, sink: cordis::core::StreamSink) -> Result<(), ErrorPayload> {
        let _ = sink.send(json!({ "ok": true })).await;
        sink.close();
        Ok(())
    }
}

#[tokio::test]
async fn service_macro_supports_call_context_stream_trace_and_window() {
    let app = App::new();
    let traces = Arc::new(Mutex::new(Vec::new()));
    assert!(app.set_trace_sink(Arc::new(TraceCollector(traces.clone()))));

    let entered_wait = Arc::new(tokio::sync::Notify::new());
    let svc_impl = Arc::new(CtxSvcImpl {
        entered_wait: entered_wait.clone(),
    });
    CtxSvcService::provide(&app.root, svc_impl.clone()).unwrap();

    // 验证 ExternService 元数据：stream_window / trace_native_calls / is_async_stream
    let adapter = CtxSvcService::adapter(svc_impl);
    assert_eq!(adapter.stream_window(), 16);
    assert!(adapter.trace_native_calls());
    assert!(adapter.is_async_stream());

    // 1. CallContext 透传（caller_meta via intercept、correlation_id、caller().plugin、未取消）
    let caller_seen = Arc::new(Mutex::new(Config::Null));
    let caller_seen_slot = caller_seen.clone();
    let caller_plugin = cordis::core::plugin_fn(
        "ctx-caller",
        cordis::core::Inject::of(&["ctx_svc@1"]),
        move |ctx: Ctx, _cfg| {
            let slot = caller_seen_slot.clone();
            Box::pin(async move {
                let intercepted = ctx
                    .intercept("ctx_svc@1", json!({ "tier": "vip" }))
                    .with_correlation("corr-42");
                let out = intercepted
                    .call_iface("ctx_svc@1", 1, "inspect", json!(["hello"]))
                    .await?;
                *slot.lock().unwrap() = out;
                Ok(())
            })
        },
    );
    app.plugin(caller_plugin, Config::Null).await.unwrap();
    let seen = caller_seen.lock().unwrap().clone();
    assert_eq!(seen["tag"], "hello");
    assert_eq!(seen["meta"]["tier"], "vip");
    assert_eq!(seen["plugin"], "ctx-caller");
    assert_eq!(seen["correlation_id"], "corr-42");
    assert_eq!(seen["cancelled"], false);

    // 2. #[ctx] 类型别名 + 非首位置 + JSON 参数元数不含 CallContext（仅 1 个参数）
    let aliased_ok = app
        .root
        .with_correlation("corr-alias")
        .call_iface("ctx_svc@1", 1, "aliased", json!(["p"]))
        .await
        .unwrap();
    assert_eq!(aliased_ok, json!("p:corr-alias"));
    let bad_arity = app
        .root
        .call_iface("ctx_svc@1", 1, "aliased", json!(["p", "extra"]))
        .await
        .unwrap_err()
        .to_string();
    assert!(bad_arity.contains("参数信封长度不符"), "{bad_arity}");

    // 3. CallOptions::with_cancel 取消在飞值调用
    let token = cordis::core::CancelToken::new();
    let root_ctx = app.root.clone();
    let call_token = token.clone();
    let call_task = tokio::spawn(async move {
        root_ctx
            .call_iface_with(
                "ctx_svc@1",
                1,
                "wait_cancel",
                json!([]),
                cordis::CallOptions::new().with_cancel(call_token),
            )
            .await
    });
    entered_wait.notified().await;
    token.cancel();
    let cancel_err = call_task.await.unwrap().unwrap_err();
    assert_eq!(
        cordis::core::classify_error_code(cancel_err.as_ref(), "fallback"),
        "svc.cancelled"
    );

    // 4. #[stream] 流式方法端到端、ErrorPayload 透传、call_iface 拒调、单值方法仍走 length-1 流
    let mut stream = app
        .root
        .with_correlation("corr-stream")
        .call_iface_stream("ctx_svc@1", 1, "chunks", json!([3]))
        .unwrap();
    let mut got = Vec::new();
    while let Some(chunk) = stream.next().await.unwrap() {
        got.push(chunk);
    }
    assert_eq!(
        got,
        vec![json!({"idx": 0}), json!({"idx": 1}), json!({"idx": 2})]
    );

    let stream_err = match app
        .root
        .call_iface_stream("ctx_svc@1", 1, "chunks", json!([999]))
    {
        Ok(mut err_stream) => err_stream.next().await.unwrap_err(),
        Err(err) => err,
    };
    assert_eq!(
        cordis::core::classify_error_code(stream_err.as_ref(), "fallback"),
        "stream.bad_count"
    );

    let stream_via_call = app
        .root
        .call_iface("ctx_svc@1", 1, "chunks", json!([1]))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        stream_via_call.contains("call_iface_stream"),
        "{stream_via_call}"
    );

    let mut single_val_stream = app
        .root
        .with_correlation("corr-single")
        .call_iface_stream("ctx_svc@1", 1, "aliased", json!(["single"]))
        .unwrap();
    assert_eq!(
        single_val_stream.next().await.unwrap(),
        Some(json!("single:corr-single"))
    );
    assert_eq!(single_val_stream.next().await.unwrap(), None);

    let mut second_stream = app
        .root
        .call_iface_stream("ctx_svc@1", 1, "single_chunk", json!([]))
        .unwrap();
    assert_eq!(
        second_stream.next().await.unwrap(),
        Some(json!({ "ok": true }))
    );
    assert_eq!(second_stream.next().await.unwrap(), None);

    // 5. T1 typed 直调（CallContext::detached）
    let typed = CtxSvcService::of(&app.root).unwrap();
    let typed_out = typed
        .aliased("typed".to_string(), cordis::CallContext::detached(None))
        .await
        .unwrap();
    assert_eq!(typed_out, "typed:none");

    // 6. TraceSink 记录了原生值调用与流调用及精确 ErrorPayload 错误码
    {
        let recorded = traces.lock().unwrap();
        assert!(
            recorded
                .iter()
                .any(|r| r.name.as_ref() == "ctx_svc@1.inspect" && matches!(r.outcome, Outcome::Ok)),
            "{recorded:?}"
        );
        assert!(
            recorded.iter().any(|r| {
                r.name.as_ref() == "ctx_svc@1.wait_cancel"
                    && matches!(&r.outcome, Outcome::Err(code) if code.as_ref() == "svc.cancelled")
            }),
            "{recorded:?}"
        );
        assert!(
            recorded.iter().any(|r| {
                r.name.as_ref() == "ctx_svc@1.chunks"
                    && matches!(&r.outcome, Outcome::Err(code) if code.as_ref() == "stream.bad_count")
            }),
            "{recorded:?}"
        );
    }

    app.close().await;
}

#[test]
fn service_level_is_async_stream_gates_all_stream_calls_outside_tokio() {
    let app = App::new();
    ErrSvcService::provide(&app.root, Arc::new(ErrSvcImpl)).unwrap();
    CtxSvcService::provide(
        &app.root,
        Arc::new(CtxSvcImpl {
            entered_wait: Arc::new(tokio::sync::Notify::new()),
        }),
    )
    .unwrap();

    // 不含 #[stream] 方法的服务：is_async_stream() == false，无 Tokio 运行时也可走单值流回退。
    assert!(!ErrSvcService::adapter(Arc::new(ErrSvcImpl)).is_async_stream());
    assert!(app
        .root
        .call_iface_stream("errsvc@1", 1, "ok_echo", json!(["sync"]))
        .is_ok());

    // 含任一 #[stream] 方法的服务：is_async_stream() == true（服务级粒度），
    // 即使调用的是同一服务上的非流式方法，在 Tokio 运行时之外走 call_iface_stream 也会被先验拦下。
    let err = match app
        .root
        .call_iface_stream("ctx_svc@1", 1, "aliased", json!(["p"]))
    {
        Ok(_) => panic!("含 #[stream] 方法的服务在无 Tokio 运行时时应先验拒绝 call_iface_stream"),
        Err(err) => err,
    };
    let stream_err = err
        .downcast_ref::<cordis::core::StreamError>()
        .expect("应返回结构化 StreamError");
    assert_eq!(
        stream_err.kind,
        cordis::core::StreamErrorKind::LifecycleUnavailable
    );
}
