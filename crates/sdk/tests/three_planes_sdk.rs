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
