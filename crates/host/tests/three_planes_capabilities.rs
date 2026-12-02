//! 平面 1 & 平面 2 宿主集成回归：
//! - T2 `OP_CAPABILITIES` 预挂载探测（`optional_inject` + `version`），零实例创建；
//! - `loader.report().capabilities()` 导出 `optionalInject`；
//! - `MethodAllowList::allow_row_declared_injects` / `allow_row_capabilities` 权限桥接；
//! - `cordis_core::ErrorPayload` 与 `cordis_abi::ErrorPayload` 单一 `TypeId` 证明。

use cordis_abi::sdk::build_plugin_with_capabilities;
use cordis_core::{
    plugin_fn, with_optional_inject, with_provision, App, BoxFuture, CallContext, Config, Ctx,
    ErrorPayload as CoreErrorPayload, ExternService, Inject, Plugin, Result,
};
use cordis_host::loader::{load_with_source, LoadedFile, LoaderConfig, PluginSource};
use cordis_host::patch::Entry;
use cordis_host::{set_method_allow_list_for, Capabilities, MethodAllowList};
use serde_json::json;
use std::any::TypeId;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[test]
fn plane2_core_and_abi_error_payload_share_identical_type_id() {
    assert_eq!(
        TypeId::of::<CoreErrorPayload>(),
        TypeId::of::<cordis_abi::ErrorPayload>(),
        "cordis_core::ErrorPayload 与 cordis_abi::ErrorPayload 必须是严格同一个类型（单一 TypeId）"
    );
}

#[test]
fn plane1_t2_op_capabilities_and_allow_list_bridge() {
    let desc = build_plugin_with_capabilities(
        "t2-engine",
        &["provider@1"],
        &["tools@1", "memory@1"],
        &["model"],
        &["engine@1"],
        Some(r#"{"type":"object"}"#),
        Some("1.4.2"),
        |_ctx, _cfg| Ok(()),
    );
    let caps = unsafe { Capabilities::of_desc(desc) };
    assert_eq!(caps.plugin, "t2-engine");
    assert_eq!(caps.version.as_deref(), Some("1.4.2"));
    assert_eq!(caps.inject, vec!["provider@1".to_string()]);
    assert_eq!(
        caps.optional_inject(),
        &["tools@1".to_string(), "memory@1".to_string()]
    );
    assert_eq!(caps.provision, vec!["engine@1".to_string()]);
    assert_eq!(caps.volatile, vec!["model".to_string()]);
    assert_eq!(cordis_host::loaded_instances(), 0, "预挂载探测不得建实例");

    let allow = MethodAllowList::new()
        .allow_row_capabilities(
            "engine-row",
            &caps,
            Some(&json!({ "optional": ["trace@1"] })),
        )
        .expect("合并并授权声明消费面");
    let caller = cordis_core::CallerIdentity {
        fiber_uid: 42,
        plugin: "t2-engine".into(),
        row_label: Some("engine-row".into()),
        is_root: false,
    };
    assert!(allow.check(&caller, "provider@1", "complete").is_ok());
    assert!(allow.check(&caller, "tools@1", "execute").is_ok());
    assert!(allow.check(&caller, "memory@1", "search").is_ok());
    assert!(allow.check(&caller, "trace@1", "emit").is_ok());
    assert!(
        allow.check(&caller, "secret@1", "steal").is_err(),
        "未声明的服务必须默认拒绝"
    );
}

#[tokio::test]
async fn plane1_loader_report_and_method_allow_list_bridge_optional_inject() {
    struct EchoService(&'static str);
    impl ExternService for EchoService {
        fn service(&self) -> &str {
            self.0
        }
        fn version(&self) -> u32 {
            1
        }
        fn methods(&self) -> Vec<String> {
            vec!["run".into()]
        }
        fn call(&self, _ctx: CallContext, _m: String, _a: Config) -> BoxFuture<Result<Config>> {
            let name = self.0;
            Box::pin(async move { Ok(json!(name)) })
        }
    }

    struct Source {
        engine_ctx: Arc<Mutex<Option<Ctx>>>,
    }
    impl PluginSource for Source {
        fn load(
            &self,
            entry: &Entry,
            _search: &[PathBuf],
            _revision: u64,
        ) -> std::result::Result<LoadedFile, String> {
            let plugin: Arc<dyn Plugin> = match entry.name.as_str() {
                "provider" => with_provision(
                    plugin_fn("provider", Inject::default(), |ctx: Ctx, _cfg| {
                        Box::pin(async move {
                            ctx.provide_iface("provider@1", Arc::new(EchoService("provider@1")))?;
                            ctx.provide_iface("tools@1", Arc::new(EchoService("tools@1")))?;
                            ctx.provide_iface("secret@1", Arc::new(EchoService("secret@1")))?;
                            Ok(())
                        })
                    }),
                    vec!["provider@1".into(), "tools@1".into(), "secret@1".into()],
                ),
                "engine" => {
                    let slot = self.engine_ctx.clone();
                    with_optional_inject(
                        with_provision(
                            plugin_fn("engine", Inject::of(&["provider@1"]), move |ctx, _| {
                                let slot = slot.clone();
                                Box::pin(async move {
                                    *slot.lock().unwrap() = Some(ctx);
                                    Ok(())
                                })
                            }),
                            vec!["engine@1".into()],
                        ),
                        vec!["tools@1".into()],
                    )
                }
                other => return Err(format!("unknown {other}")),
            };
            let path = PathBuf::from(format!("<mem:{}>", entry.name));
            Ok(LoadedFile {
                plugin,
                source: path.clone(),
                staged: path,
                fingerprint: None,
            })
        }
    }

    let app = App::new();
    let engine_ctx = Arc::new(Mutex::new(None));
    let engine_template = with_optional_inject(
        plugin_fn("engine", Inject::of(&["provider@1"]), |_, _| {
            Box::pin(async { Ok(()) })
        }),
        vec!["tools@1".into()],
    );
    let allow = MethodAllowList::new()
        .allow_row_declared_injects("engine", &*engine_template, None)
        .unwrap();
    set_method_allow_list_for(&app.root, Some(allow));

    let path = std::env::temp_dir().join(format!("cordis-p1-opt-{}.yml", std::process::id()));
    std::fs::write(
        &path,
        "- id: provider\n  name: provider\n- id: engine\n  name: engine\n",
    )
    .unwrap();
    let config = LoaderConfig {
        path: path.to_string_lossy().into_owned(),
        patches: Vec::new(),
        plugin_dir: None,
        strict: true,
        strict_cycles: false,
        strict_sidecars: false,
        hmr: None,
        js_evaluator: None,
        interpolation: cordis_host::loader::InterpolationMode::Builtin,
        dispatch_policy: None,
        host_limits: None,
        dependency_plan: Vec::new(),
    };
    let _state = load_with_source(
        app.root.clone(),
        config,
        Arc::new(Source {
            engine_ctx: engine_ctx.clone(),
        }),
    )
    .await
    .unwrap();

    let report = app
        .root
        .require("loader.report")
        .unwrap()
        .downcast::<cordis_core::ExternValue>()
        .unwrap()
        .0
        .clone();
    let engine_row = report["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["label"] == "engine")
        .unwrap();
    assert_eq!(engine_row["inject"], json!(["provider@1"]));
    assert_eq!(engine_row["optionalInject"], json!(["tools@1"]));

    let ctx = engine_ctx.lock().unwrap().clone().unwrap();
    assert_eq!(
        ctx.call_iface("provider@1", 1, "run", json!({}))
            .await
            .unwrap(),
        json!("provider@1")
    );
    assert_eq!(
        ctx.call_iface("tools@1", 1, "run", json!({}))
            .await
            .unwrap(),
        json!("tools@1")
    );
    let denied = ctx
        .call_iface("secret@1", 1, "run", json!({}))
        .await
        .unwrap_err();
    assert!(
        denied
            .downcast_ref::<cordis_core::MethodUnauthorized>()
            .is_some(),
        "未声明的服务必须被白名单拒绝：{denied}"
    );
    let _ = std::fs::remove_file(&path);
    app.close().await;
}
