//! 平面 1 CLI 能力审阅一致性回归：`cordis inspect`（预挂载）与 `cordis status`（已挂载）
//! 必须以完全相同的口径暴露插件静态声明的 `optional_inject` 与行级 `inject` 合并结果。

use cordis_core::{plugin_fn, with_optional_inject, with_provision, Inject, Plugin};
use cordis_host::loader::{LoadedFile, PluginSource};
use cordis_host::patch::Entry;
use cordis_host::set_plugin_source;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

struct EngineSource;

impl PluginSource for EngineSource {
    fn load(
        &self,
        entry: &Entry,
        _search: &[PathBuf],
        _revision: u64,
    ) -> Result<LoadedFile, String> {
        let plugin: Arc<dyn Plugin> = match entry.name.as_str() {
            "provider" => with_provision(
                plugin_fn("provider", Inject::default(), |_, _| {
                    Box::pin(async { Ok(()) })
                }),
                vec!["provider@1".into()],
            ),
            "engine" => with_optional_inject(
                with_provision(
                    plugin_fn("engine", Inject::of(&["provider@1"]), |_, _| {
                        Box::pin(async { Ok(()) })
                    }),
                    vec!["engine@1".into()],
                ),
                vec!["tools@1".into(), "memory@1".into()],
            ),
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

#[tokio::test]
async fn inspect_and_status_report_identical_plugin_declared_optional_inject() {
    cordis_host::source::set_allow_unverified(true);
    set_plugin_source(Arc::new(EngineSource));

    // 行级配置把 memory@1 提升为 required，同时追加 trace@1 为 optional
    let yaml = "\
- id: provider
  name: provider
- id: engine
  name: engine
  inject:
    required: [memory@1]
    optional: [trace@1]
";
    let path = std::env::temp_dir().join(format!("cordis-cli-opt-{}.yml", std::process::id()));
    std::fs::write(&path, yaml).unwrap();

    // 1. 预挂载 inspect（0 挂载）
    let inspect = cordis_cli::inspect(&path).expect("inspect 成功");
    assert_eq!(inspect.mounted, 0);
    let eng_inspect = inspect
        .rows
        .iter()
        .find(|r| r.label == "engine")
        .expect("engine row");
    assert_eq!(eng_inspect.inject_required, vec!["memory@1", "provider@1"]);
    assert_eq!(eng_inspect.inject_optional, vec!["tools@1", "trace@1"]);
    assert_eq!(
        eng_inspect.inject,
        vec!["memory@1", "provider@1", "tools@1", "trace@1"]
    );
    let inspect_json = inspect.to_json();
    let eng_ij = inspect_json["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["label"] == "engine")
        .unwrap();
    assert_eq!(
        eng_ij["inject"]["required"],
        json!(["memory@1", "provider@1"])
    );
    assert_eq!(eng_ij["inject"]["optional"], json!(["tools@1", "trace@1"]));

    // 2. 运行期 status
    let status = cordis_cli::status_with_source(
        &path,
        cordis_cli::RunOptions::default(),
        Arc::new(EngineSource),
    )
    .await
    .expect("status 成功");
    let eng_status = status
        .capabilities
        .iter()
        .find(|r| r.label == "engine")
        .expect("engine capability row");
    assert_eq!(eng_status.inject, eng_inspect.inject_required);
    assert_eq!(eng_status.inject_optional, eng_inspect.inject_optional);
    assert!(
        status
            .render()
            .contains("inject optional: tools@1, trace@1"),
        "status 文本渲染必须包含 inject optional:\n{}",
        status.render()
    );
    let status_json = status.to_json();
    let eng_sj = status_json["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["label"] == "engine")
        .unwrap();
    assert_eq!(eng_sj["inject"], json!(["memory@1", "provider@1"]));
    assert_eq!(eng_sj["inject_optional"], json!(["tools@1", "trace@1"]));

    let _ = std::fs::remove_file(&path);
}
