//! `cordis-cli` 的**库面**（M5 起）。
//!
//! 子命令的实现在这里、`main.rs` 只做参数解析与打印——这样 A5 才可判定：
//! "能力清单能在 mount 之前得到"这件事要能在**进程内**被断言
//! （只有进程内才能塞假 `PluginSource`；D9 把真 DLL 的断言留给 spike）。
//!
//! # `inspect` 的两条纪律
//! 1. **永不挂载**：不建 fiber、不注册实例——`InspectReport.mounted` 恒为 0，
//!    这正是 A5 的判据。探针仍会加载动态库并调用 `OP_PING` / `OP_VOLATILE_PATHS`；
//!    它是“不建实例”，不是“不执行插件代码”。
//! 2. 每行给全 **inject / provision / volatile** 三项，未声明 provision 的行
//!    单独列进 `undeclared`（"这行的权限面没人声明过"，装载前就该看得见）。

use cordis_core::{App, CloseReport, CloseStatus, LifecyclePolicy, ServiceInfo, UID_DISPOSED};
use cordis_host::loader::{
    load_with_source, CorrelatedPendingRow, FailedRow, InterpolationMode, LoaderConfig,
    LoaderState, PendingRow, PluginSource,
};
use cordis_host::patch::{
    apply_entry_patches, merge_effective_inject, parse_entries, parse_patches, Entry,
};
use cordis_host::{
    set_lifecycle_policy_for, set_method_allow_list_for, set_startup_policy_for,
    FailureDisposition, MethodAllowList, StartupPolicy,
};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod service;
pub mod shutdown;

const CAPABILITY_ORIGIN: &str = cordis_host::CAPABILITY_ORIGIN;
const INJECT_SOURCE: &str = "plugin+config-entry";
const PROVENANCE_MANIFEST: &str = "manifest";
const PROVENANCE_MISSING: &str = "missing/manifest";

/// artifact 的 provenance 状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProvenanceSource {
    /// sidecar `<artifact>.manifest.json` 存在且可解析。
    Manifest,
    /// sidecar 缺失或不可解析（`source = missing/manifest`）。
    MissingManifest,
}

impl ProvenanceSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ProvenanceSource::Manifest => PROVENANCE_MANIFEST,
            ProvenanceSource::MissingManifest => PROVENANCE_MISSING,
        }
    }
}

/// 一份 artifact 的来源摘要（审计面；不参与准入决策）。
///
/// `sha256` 是宿主对**实际文件**的计算值；manifest 的 id / version / revision /
/// abi_version 是发布方自述。`source == missing/manifest` 表示 sidecar 缺失或
/// 不可解析——此时 manifest 字段全部为 `None`，但 artifact 路径与（可读时）
/// SHA256 仍会显示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provenance {
    pub artifact: String,
    pub sha256: Option<String>,
    pub source_revision: Option<String>,
    pub id: Option<String>,
    pub version: Option<String>,
    pub abi_version: Option<u32>,
    /// manifest 自述的 hash，便于与 `sha256` 对照。
    pub manifest_sha256: Option<String>,
    /// manifest 记录的接口规范原文 hash（没有 sidecar/未声明时为 None）。
    pub iface_spec_sha256: Option<String>,
    /// `sha256 == manifest_sha256`；sidecar 缺失时为 None。
    pub manifest_hash_matches: Option<bool>,
    /// 当前进程的准入模式：enforced / dev-unverified / denied。
    pub admission: String,
    pub source: ProvenanceSource,
}

impl Provenance {
    /// 只读审计：读取 artifact 的实际 SHA256 与其 sidecar manifest。永不 panic。
    pub fn from_artifact(artifact: impl AsRef<Path>) -> Self {
        let path = artifact.as_ref();
        let sha256 = cordis_host::source::sha256_file(path).ok();
        let admission = cordis_host::source::admission_mode().to_string();
        match cordis_host::source::read_manifest(path) {
            Ok(manifest) => {
                let manifest_hash_matches = sha256
                    .as_deref()
                    .map(|actual| actual.eq_ignore_ascii_case(&manifest.sha256));
                Self {
                    artifact: path.display().to_string(),
                    sha256,
                    source_revision: Some(manifest.source_revision),
                    id: Some(manifest.id),
                    version: Some(manifest.version),
                    abi_version: Some(manifest.abi_version),
                    manifest_sha256: Some(manifest.sha256),
                    iface_spec_sha256: manifest_iface_spec_sha256(path),
                    manifest_hash_matches,
                    admission,
                    source: ProvenanceSource::Manifest,
                }
            }
            Err(_) => Self {
                artifact: path.display().to_string(),
                sha256,
                source_revision: None,
                id: None,
                version: None,
                abi_version: None,
                manifest_sha256: None,
                iface_spec_sha256: None,
                manifest_hash_matches: None,
                admission,
                source: ProvenanceSource::MissingManifest,
            },
        }
    }

    fn render_lines(&self, indent: &str, out: &mut String) {
        out.push_str(&format!(
            "{indent}provenance source = {}\n",
            self.source.as_str()
        ));
        out.push_str(&format!("{indent}admission: {}\n", self.admission));
        out.push_str(&format!(
            "{indent}artifact: {}\n",
            display_or_missing(Some(self.artifact.as_str()))
        ));
        out.push_str(&format!(
            "{indent}sha256: {}\n",
            display_or_missing(self.sha256.as_deref())
        ));
        out.push_str(&format!(
            "{indent}manifest sha256: {}\n",
            display_or_missing(self.manifest_sha256.as_deref())
        ));
        out.push_str(&format!(
            "{indent}hash matches manifest: {}\n",
            self.manifest_hash_matches
                .map(|matches| matches.to_string())
                .unwrap_or_else(|| "(missing)".to_string())
        ));
        out.push_str(&format!(
            "{indent}source_revision: {}\n",
            display_or_missing(self.source_revision.as_deref())
        ));
        out.push_str(&format!(
            "{indent}iface_spec_sha256: {}\n",
            display_or_missing(self.iface_spec_sha256.as_deref())
        ));
        if self.source == ProvenanceSource::Manifest {
            out.push_str(&format!(
                "{indent}manifest: id={} version={} abi_version={}\n",
                display_or_missing(self.id.as_deref()),
                display_or_missing(self.version.as_deref()),
                self.abi_version
                    .map(|version| version.to_string())
                    .unwrap_or_else(|| "(missing)".to_string()),
            ));
        } else {
            out.push_str(&format!("{indent}manifest: (missing)\n"));
        }
    }

    fn to_json(&self) -> serde_json::Value {
        let manifest = self.source.eq(&ProvenanceSource::Manifest).then(|| {
            serde_json::json!({
                "id": self.id,
                "version": self.version,
                "abi_version": self.abi_version,
            })
        });
        serde_json::json!({
            "artifact": self.artifact,
            "sha256": self.sha256,
            "source": self.source.as_str(),
            "admission": self.admission,
            "manifest_sha256": self.manifest_sha256,
            "iface_spec_sha256": self.iface_spec_sha256,
            "manifest_hash_matches": self.manifest_hash_matches,
            "source_revision": self.source_revision,
            "manifest": manifest,
        })
    }
}

fn display_or_missing(value: Option<&str>) -> &str {
    value.filter(|text| !text.is_empty()).unwrap_or("(missing)")
}

/// sidecar manifest 里的可选接口规范 hash。
///
/// 不进入 `PluginManifest`：那是 0.1 的公开字面量构造 DTO，加字段属 0.2 级
/// 变更（ADR 0005/0006）。这里只做透明的审计读取：字段是字符串就保留原文，
/// 非字符串/不可解析返回 `None`，不把它伪装成已校验的身份。
fn manifest_iface_spec_sha256(artifact: &Path) -> Option<String> {
    let text = std::fs::read_to_string(cordis_host::source::manifest_path(artifact)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("iface_spec_sha256")?.as_str().map(str::to_string)
}

/// `status` 里每行挂载的 provenance。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowProvenance {
    pub label: String,
    pub provenance: Provenance,
}

/// `status` 里每行的**契约面**：声明 + 运行期注册的服务方法名。
///
/// 与 `loader.report().capabilities[]` 同源；这里去掉 `js`（其形状是
/// `serde_json::Value`，而 `StatusReport` 要能整体比较），补上该 fiber 的
/// `services`。`services` 在 `status_with_source` 关闭装载树**之前**抓取。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityRow {
    pub label: String,
    pub plugin: String,
    /// 实现方 fiber 的 uid；失活时是 [`UID_DISPOSED`]。
    pub uid: u64,
    /// 已暂存副本的内容哈希（非文件来源为 `builtin`，读取失败为 `unavailable: ...`）。
    pub sha256: String,
    /// 插件声明与行级 inject 合并后的必需消费面（升序去重）。
    pub inject: Vec<String>,
    /// 插件声明与行级 inject 合并后的可选消费面（升序去重，与 required 冲突时归 required）。
    pub inject_optional: Vec<String>,
    /// 插件声明能安装的 key（升序去重）。
    pub provision: Vec<String>,
    /// 插件自述的**配置** schema（不是服务 IO schema）。
    pub schema: Option<String>,
    /// sidecar manifest 记录的接口规范原文 hash（没有 manifest/未声明时为 None）。
    pub iface_spec_sha256: Option<String>,
    /// volatile 路径声明（插件声明顺序）。
    pub volatile: Vec<String>,
    /// 该 fiber 经 `provide_iface` / JSON 面注册的可调用服务。
    pub services: Vec<ServiceInfo>,
}

impl CapabilityRow {
    fn render_lines(&self, out: &mut String) {
        let uid = if self.uid == UID_DISPOSED {
            "UID_DISPOSED".to_string()
        } else {
            self.uid.to_string()
        };
        out.push_str(&format!(
            "- {} (plugin: {}, uid: {}, sha256: {})\n",
            self.label, self.plugin, uid, self.sha256
        ));
        out.push_str(&format!("  inject: {}\n", list(&self.inject)));
        out.push_str(&format!(
            "  inject optional: {}\n",
            list(&self.inject_optional)
        ));
        out.push_str(&format!("  provision: {}\n", list(&self.provision)));
        let schema = self.schema.as_deref().map(compact_json);
        out.push_str(&format!(
            "  schema: {}\n",
            schema.as_deref().unwrap_or("(none)")
        ));
        out.push_str(&format!(
            "  iface_spec_sha256: {}\n",
            self.iface_spec_sha256.as_deref().unwrap_or("(none)")
        ));
        out.push_str(&format!("  volatile: {}\n", list(&self.volatile)));
        if self.services.is_empty() {
            out.push_str("  services: (none)\n");
        } else {
            out.push_str("  services:\n");
            for service in &self.services {
                out.push_str(&format!(
                    "  - {} (version {}): {}\n",
                    service.name,
                    service.version,
                    list(&service.methods)
                ));
            }
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "label": self.label,
            "plugin": self.plugin,
            "uid": self.uid,
            "sha256": self.sha256,
            "inject": self.inject,
            "inject_optional": self.inject_optional,
            "provision": self.provision,
            "schema": self.schema,
            "iface_spec_sha256": self.iface_spec_sha256,
            "volatile": self.volatile,
            "services": self.services.iter().map(|service| serde_json::json!({
                "name": service.name,
                "version": service.version,
                "methods": service.methods,
            })).collect::<Vec<_>>(),
        })
    }
}

/// 一行插件的能力面（装载**之前**读到的）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectRow {
    /// 行标识（`id`，缺省时用插件名）。
    pub label: String,
    /// 插件显示名（来自 desc 或插件自己）。
    pub plugin: String,
    /// 插件自述的可选版本（不是 ABI 授权）。
    pub version: Option<String>,
    /// 这一行要消费的服务：**行级 inject ∪ 插件声明**（升序去重）。
    pub inject: Vec<String>,
    /// 必需依赖：插件声明 + 行级 `required`（升序去重）。
    pub inject_required: Vec<String>,
    /// 可选依赖：行级 `optional`（升序去重；与 required 冲突时归 required）。
    pub inject_optional: Vec<String>,
    /// 插件声明能安装的 key（升序去重）。
    pub provision: Vec<String>,
    /// volatile 路径声明（升序去重）。
    pub volatile: Vec<String>,
    /// 插件自述的配置 schema（合法 JSON 对象；未声明 ⇒ `None`）。
    pub schema: Option<String>,
    /// 声明了 schema 但不可展示时的原因（未声明 ⇒ `None`）。
    pub schema_error: Option<String>,
    /// artifact 路径、SHA256 与 sidecar manifest 的来源摘要。
    pub provenance: Provenance,
}

/// `inspect` 的产物。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectReport {
    pub rows: Vec<InspectRow>,
    /// **恒为 0**：inspect 不挂载（A5 的判据）。
    pub mounted: usize,
    /// 未声明 provision 的行（按行序）。
    pub undeclared: Vec<String>,
}

impl InspectReport {
    /// 打印面（`cordis inspect` 的输出；测试也断言它）。
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("mounted = {}\n", self.mounted));
        if self.undeclared.is_empty() {
            out.push_str("undeclared provision = (none)\n");
        } else {
            out.push_str(&format!(
                "undeclared provision = {}\n",
                self.undeclared.join(", ")
            ));
        }
        out.push_str(&format!(
            "capability source = {CAPABILITY_ORIGIN} (not approval)\n"
        ));
        out.push_str(&format!("inject source = {INJECT_SOURCE}\n"));
        for row in &self.rows {
            out.push_str(&format!("- {} (plugin: {})\n", row.label, row.plugin));
            row.provenance.render_lines("  ", &mut out);
            out.push_str(&format!(
                "  inject required: {}\n",
                list(&row.inject_required)
            ));
            out.push_str(&format!(
                "  inject optional: {}\n",
                list(&row.inject_optional)
            ));
            out.push_str(&format!(
                "  version: {}\n",
                row.version.as_deref().unwrap_or("(none)")
            ));
            out.push_str(&format!("  provision: {}\n", list(&row.provision)));
            out.push_str(&format!("  volatile: {}\n", list(&row.volatile)));
            let schema = match (&row.schema, &row.schema_error) {
                (Some(text), _) => compact_json(text),
                (None, Some(error)) => format!("(invalid: {error})"),
                (None, None) => "(none)".to_string(),
            };
            out.push_str(&format!("  schema: {schema}\n"));
        }
        out
    }

    /// 机器可读的输出面（`cordis inspect --json`）。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "mounted": self.mounted,
            "source": CAPABILITY_ORIGIN,
            "inject_source": INJECT_SOURCE,
            "undeclared": self.undeclared,
            "rows": self.rows.iter().map(|row| serde_json::json!({
                "label": row.label,
                "plugin": row.plugin,
                "version": row.version,
                "inject": {
                    "required": row.inject_required,
                    "optional": row.inject_optional,
                },
                "provision": row.provision,
                "volatile": row.volatile,
                "schema": row.schema,
                "schema_error": row.schema_error,
                "provenance": row.provenance.to_json(),
            })).collect::<Vec<_>>(),
        })
    }
}

fn list(items: &[String]) -> String {
    if items.is_empty() {
        "(none)".to_string()
    } else {
        items.join(", ")
    }
}

/// schema 原文可能是多行；文本报告按行输出，必须压成单行 JSON。
fn compact_json(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .map(|value| value.to_string())
        .unwrap_or_else(|_| text.to_string())
}

fn parent_dir(path: &Path) -> PathBuf {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 审阅一份配置文件的**每一行**：解析行 → 预挂载探测（[`cordis_host::probe_capabilities`]）
/// → 汇总。**一行都不挂**。
pub fn inspect(config_path: &Path) -> Result<InspectReport, String> {
    inspect_in(config_path, &[parent_dir(config_path)])
}

/// [`inspect`] 的显式搜索目录版本（CLI 的 `--plugin-dir` 用）。
pub fn inspect_in(config_path: &Path, search: &[PathBuf]) -> Result<InspectReport, String> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|err| format!("读取 {} 失败: {err}", config_path.display()))?;
    let entries = parse_entries(&text)?;
    inspect_entries(&entries, search)
}

/// 按装载器同一套结构行标走法遍历配置树：
/// 1. 组行与静态禁用行同样推进匿名序号，确保 `name#N` 行标与装载器完全一致；
/// 2. 在整棵树上检测重复行标（重复 `id` 或与生成行标碰撞），立即返回可读错误；
/// 3. 跳过静态 `disabled: true` 行及其子树下的叶子行（与装载器预检及 `status`/`run` 对齐），
///    仅返回需要探测的叶子行（含动态 `disabled: !!js` 行，因为静态阶段无法求值）。
fn collect_inspectable_entries(entries: &[Entry]) -> Result<Vec<(String, &Entry)>, String> {
    fn stable_label(
        entry: &Entry,
        ordinals: &mut std::collections::HashMap<String, usize>,
    ) -> String {
        if let Some(id) = &entry.id {
            return id.clone();
        }
        let counter = ordinals.entry(entry.name.clone()).or_insert(0);
        let label = format!("{}#{}", entry.name, *counter);
        *counter += 1;
        label
    }

    fn visit<'a>(
        entries: &'a [Entry],
        disabled_by_ancestor: bool,
        ordinals: &mut std::collections::HashMap<String, usize>,
        seen: &mut std::collections::HashSet<String>,
        out: &mut Vec<(String, &'a Entry)>,
    ) -> Result<(), String> {
        for entry in entries {
            let label = stable_label(entry, ordinals);
            if !seen.insert(label.clone()) {
                return Err(format!(
                    "配置包含重复行标识 \"{label}\"（两行解析成同一个 label，请给它们不同的 id）"
                ));
            }
            let disabled = disabled_by_ancestor || entry.disabled;
            if entry.group {
                visit(&entry.children, disabled, ordinals, seen, out)?;
                continue;
            }
            if disabled {
                continue;
            }
            out.push((label, entry));
        }
        Ok(())
    }

    let mut ordinals = std::collections::HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    visit(entries, false, &mut ordinals, &mut seen, &mut out)?;
    Ok(out)
}

/// [`inspect`] 的内核：直接给条目与搜索目录（测试与将来 `cordis validate` 共用）。
pub fn inspect_entries(entries: &[Entry], search: &[PathBuf]) -> Result<InspectReport, String> {
    let mut rows = Vec::new();
    let mut undeclared = Vec::new();
    // 与装载器共用 `stable_label` 规则：展开组行、拒绝重复行标、跳过静态 disabled 行。
    for (index, (label, entry)) in collect_inspectable_entries(entries)?
        .into_iter()
        .enumerate()
    {
        let caps = cordis_host::probe_capabilities_in(Path::new(&entry.name), search)
            .map_err(|err| format!("第 {} 行（{label}）探测失败: {err}", index + 1))?;
        // 与装载器共用同一份合并口径：合并插件声明（required + optional）与行级 inject。
        let schema = caps.schema().map(str::to_string);
        let schema_error = caps.schema_error().map(str::to_string);
        let effective =
            merge_effective_inject(&caps.inject, caps.optional_inject(), entry.inject.as_ref())
                .map_err(|err| {
                    format!("第 {} 行（{label}）的 inject 声明无效: {err}", index + 1)
                })?;
        let inject = effective.all();
        let required = effective.required;
        let optional = effective.optional;

        // 审计面用**原始 artifact**：解析不到（例如测试注入的假源）时保留配置里的
        // 名字，`Provenance` 会明确显示 `missing/manifest`，而不是拒绝整个 inspect。
        let artifact = cordis_host::resolve_plugin_path(&entry.name, search)
            .unwrap_or_else(|_| PathBuf::from(&entry.name));
        let row = InspectRow {
            label,
            plugin: caps.plugin,
            version: caps.version,
            inject,
            inject_required: required,
            inject_optional: optional,
            provision: caps.provision,
            volatile: caps.volatile,
            schema,
            schema_error,
            provenance: Provenance::from_artifact(artifact),
        };
        if row.provision.is_empty() {
            undeclared.push(row.label.clone());
        }
        rows.push(row);
    }
    Ok(InspectReport {
        rows,
        mounted: 0,
        undeclared,
    })
}

/// `validate` 的产物：审阅面 + patch 层警告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidateReport {
    pub inspect: InspectReport,
    pub warnings: Vec<String>,
}

impl ValidateReport {
    pub fn render(&self) -> String {
        let mut out = self.inspect.render();
        if self.warnings.is_empty() {
            out.push_str("patch warnings = (none)\n");
        } else {
            out.push_str("patch warnings:\n");
            for warning in &self.warnings {
                out.push_str(&format!("- {warning}\n"));
            }
        }
        out
    }
}

/// 验证主配置 + patch 层，**不挂载任何插件**。
pub fn validate(config_path: &Path, patches: &[PathBuf]) -> Result<ValidateReport, String> {
    validate_in(config_path, patches, &[parent_dir(config_path)])
}

/// [`validate`] 的显式搜索目录版本（CLI 的 `--plugin-dir` 用）。
pub fn validate_in(
    config_path: &Path,
    patches: &[PathBuf],
    search: &[PathBuf],
) -> Result<ValidateReport, String> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|err| format!("读取 {} 失败: {err}", config_path.display()))?;
    let mut entries = parse_entries(&text)?;
    let base_dir = parent_dir(config_path);

    let mut warnings = Vec::new();
    for patch_path in patches {
        let path = if patch_path.is_absolute() {
            patch_path.clone()
        } else {
            base_dir.join(patch_path)
        };
        let text = std::fs::read_to_string(&path)
            .map_err(|err| format!("读取 patch {} 失败: {err}", path.display()))?;
        let layer = parse_patches(&text)?;
        let mut warn = |message: &str| warnings.push(message.to_string());
        entries = apply_entry_patches(entries, &layer, &mut warn);
    }

    let inspect = inspect_entries(&entries, search).map_err(|err| {
        if warnings.is_empty() {
            err
        } else {
            format!("{err}\npatch warnings:\n- {}", warnings.join("\n- "))
        }
    })?;
    Ok(ValidateReport { inspect, warnings })
}

/// `run` 启动错误的分类。入口据此区分配置错误与运行时错误。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunErrorKind {
    Config,
    Runtime,
}

/// CLI 运行错误：消息 + 可供入口映射退出码的分类。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunError {
    pub kind: RunErrorKind,
    pub message: String,
}

impl RunError {
    pub fn config(message: impl Into<String>) -> Self {
        Self {
            kind: RunErrorKind::Config,
            message: message.into(),
        }
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            kind: RunErrorKind::Runtime,
            message: message.into(),
        }
    }

    /// 配置错误 → 3，运行时错误 → 4。
    pub fn exit_code(&self) -> u8 {
        match self.kind {
            RunErrorKind::Config => 3,
            RunErrorKind::Runtime => 4,
        }
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RunError {}

/// 启动前的纯配置检查：只读、只解析，不探测、不挂载。
///
/// 这样 `RunSession::start` 能把“配置本身不合法”与“配置合法但插件启动失败”
/// 分开报给入口，后者映射为运行时退出码。
fn precheck_config(config_path: &Path, patches: &[PathBuf]) -> Result<(), RunError> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|err| RunError::config(format!("读取 {} 失败: {err}", config_path.display())))?;
    parse_entries(&text).map_err(RunError::config)?;

    let base_dir = parent_dir(config_path);
    for patch_path in patches {
        let path = if patch_path.is_absolute() {
            patch_path.clone()
        } else {
            base_dir.join(patch_path)
        };
        let text = std::fs::read_to_string(&path).map_err(|err| {
            RunError::config(format!("读取 patch {} 失败: {err}", path.display()))
        })?;
        parse_patches(&text).map_err(RunError::config)?;
    }
    Ok(())
}

/// `run` / `status` 的启动参数。
#[derive(Clone, Debug)]
pub struct RunOptions {
    pub patches: Vec<PathBuf>,
    pub plugin_dir: Option<PathBuf>,
    pub strict: bool,
    /// `plan_entry` 报错时是否按严格预检失败（同时遵循行级 `Optional` 与 `StartupPolicy`）。
    pub strict_sidecars: bool,
    /// 可选启动策略：独立控制 `Source` / `Integrity` / `PersistedState` 处置与程序化行级覆盖。
    pub startup_policy: Option<StartupPolicy>,
    /// 可选生命周期三段等待预算（`apply` / `drain` / `dispose`）。
    pub lifecycle_policy: Option<LifecyclePolicy>,
    /// 可选宿主方法白名单（默认拒绝）。
    pub method_allow_list: Option<MethodAllowList>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            patches: Vec::new(),
            plugin_dir: None,
            strict: true,
            strict_sidecars: false,
            startup_policy: None,
            lifecycle_policy: None,
            method_allow_list: None,
        }
    }
}

/// 一次运行结束后的快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunReport {
    /// 关闭前装载表里的行标（排序）。
    pub mounted: Vec<String>,
    /// 优雅关闭整棵 App 树的结构化报告（区分 `Completed` / `CompletedWithErrors` / `TimedOut` / `Deferred`）。
    pub close_report: CloseReport,
}

/// 装载后的诊断快照（`status` 命令）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusReport {
    pub mounted: Vec<String>,
    /// 因 `disabled`（自身或祖先）而休眠的行标。
    pub disabled: Vec<String>,
    pub pending: Vec<PendingRow>,
    /// 带同隔离域失败上游关联的未就绪诊断。
    pub correlated_pending: Vec<CorrelatedPendingRow>,
    /// 声明级依赖环路径（首尾同名）。
    pub cycles: Vec<Vec<String>>,
    /// 最近一次对账的逐行失败消息（`--no-strict` 下仍会返回）。
    pub failed: Vec<String>,
    /// 结构化已知失败行（含故障分类、行启动级别、是否降级与声明 provides）。
    pub failed_rows: Vec<FailedRow>,
    /// 被行级 `Optional` 或 `StartupPolicy` 降级的行列表。
    pub degraded: Vec<FailedRow>,
    /// 持久化状态错误列表（损坏配置/patch 启动降级或运行期回写/重载失败）。
    pub persisted_state_errors: Vec<FailedRow>,
    /// `status` 退出前关闭装载树的结构化关闭报告。
    pub close_report: CloseReport,
    /// 每个已挂载行的 artifact / SHA256 / sidecar manifest 来源摘要。
    pub provenance: Vec<RowProvenance>,
    /// 每个已挂载行的契约面（声明 + 服务方法名），按 label 升序。
    pub capabilities: Vec<CapabilityRow>,
}

impl StatusReport {
    /// 无阻断失败、无未降级持久化错误且关闭清理干净才算健康；
    /// `disabled` / `pending` / 声明级环 / 已显式降级行是诊断信息，不是失败。
    pub fn is_healthy(&self) -> bool {
        self.failed.is_empty()
            && self.failed_rows.iter().all(|row| row.degraded)
            && self.persisted_state_errors.iter().all(|err| err.degraded)
            && self.close_report.status == CloseStatus::Completed
    }

    /// 是否存在策略降级的行或持久化状态错误（便于运维识别“可运行但已降级”）。
    pub fn has_degraded(&self) -> bool {
        !self.degraded.is_empty() || self.persisted_state_errors.iter().any(|err| err.degraded)
    }

    pub fn render(&self) -> String {
        let mut out = format!("mounted = {}\n", self.mounted.len());
        out.push_str(&format!(
            "capability source = {CAPABILITY_ORIGIN} (not approval)\n"
        ));
        out.push_str(&format!("inject source = {INJECT_SOURCE}\n"));
        if self.provenance.is_empty() {
            out.push_str("provenance = (none)\n");
        } else {
            out.push_str("provenance:\n");
            for row in &self.provenance {
                out.push_str(&format!("- {}\n", row.label));
                row.provenance.render_lines("  ", &mut out);
            }
        }
        if self.capabilities.is_empty() {
            out.push_str("capabilities = (none)\n");
        } else {
            out.push_str("capabilities:\n");
            for row in &self.capabilities {
                row.render_lines(&mut out);
            }
        }
        if self.disabled.is_empty() {
            out.push_str("disabled = (none)\n");
        } else {
            out.push_str("disabled:\n");
            for label in &self.disabled {
                out.push_str(&format!("- {label}\n"));
            }
        }
        if self.cycles.is_empty() {
            out.push_str("cycles = (none)\n");
        } else {
            out.push_str("cycles:\n");
            for cycle in &self.cycles {
                out.push_str(&format!("- {}\n", cycle.join(" -> ")));
            }
        }
        if self.correlated_pending.is_empty() {
            out.push_str("pending = (none)\n");
        } else {
            out.push_str("pending:\n");
            for row in &self.correlated_pending {
                out.push_str(&format!("- {} (plugin: {})\n", row.label, row.plugin));
                for item in &row.missing {
                    out.push_str(&format!(
                        "  missing {}: {}",
                        item.inject.key,
                        item.inject.reason.as_str()
                    ));
                    if !item.inject.related.is_empty() {
                        out.push_str(&format!(" (related: {})", item.inject.related.join(", ")));
                    }
                    out.push('\n');
                    for up in &item.failed_upstream {
                        out.push_str(&format!(
                            "    failed upstream: {} (plugin: {}, category: {}, startup: {}, degraded: {}, matched: {}): {}\n",
                            up.label,
                            up.plugin,
                            up.category.as_str(),
                            up.startup.as_str(),
                            up.degraded,
                            up.matched_key,
                            up.message
                        ));
                    }
                }
            }
        }
        if self.failed.is_empty() {
            out.push_str("failed = (none)\n");
        } else {
            out.push_str("failed:\n");
            for failure in &self.failed {
                out.push_str(&format!("- {failure}\n"));
            }
        }
        if !self.degraded.is_empty() {
            out.push_str("degraded:\n");
            for row in &self.degraded {
                out.push_str(&format!(
                    "- {} [category={}, startup={}]: {}\n",
                    row.label,
                    row.category.as_str(),
                    row.startup.as_str(),
                    row.message
                ));
            }
        }
        if !self.persisted_state_errors.is_empty() {
            out.push_str("persisted_state_errors:\n");
            for row in &self.persisted_state_errors {
                out.push_str(&format!(
                    "- {} [degraded={}]: {}\n",
                    row.label, row.degraded, row.message
                ));
            }
        }
        if self.close_report.status != CloseStatus::Completed {
            out.push_str(&format!(
                "close: {} (errors: {}, still_running: {})\n",
                self.close_report.status.as_str(),
                self.close_report.errors.len(),
                self.close_report.still_running
            ));
            for err in &self.close_report.errors {
                out.push_str(&format!(
                    "  - {}#{} [{}]: {}\n",
                    err.fiber,
                    err.uid,
                    err.kind.as_str(),
                    err.message
                ));
            }
        }
        out
    }

    pub fn to_json(&self) -> serde_json::Value {
        let failed_row_json = |row: &FailedRow| {
            serde_json::json!({
                "label": row.label,
                "plugin": row.plugin,
                "category": row.category.as_str(),
                "startup": row.startup.as_str(),
                "degraded": row.degraded,
                "provides": row.provides,
                "message": row.message,
            })
        };
        serde_json::json!({
            // 与 `LoaderState::report()` 对齐：mounted 是计数，行标另列。
            "mounted": self.mounted.len(),
            "mounted_labels": self.mounted,
            "disabled": self.disabled,
            "source": CAPABILITY_ORIGIN,
            "inject_source": INJECT_SOURCE,
            "cycles": self.cycles,
            "provenance": self.provenance.iter().map(|row| {
                let mut value = row.provenance.to_json();
                value["label"] = serde_json::Value::String(row.label.clone());
                value
            }).collect::<Vec<_>>(),
            "capabilities": self.capabilities.iter().map(CapabilityRow::to_json).collect::<Vec<_>>(),
            "pending": self.correlated_pending.iter().map(|row| serde_json::json!({
                "label": row.label,
                "plugin": row.plugin,
                "missing": row.missing.iter().map(|item| {
                    let mut obj = serde_json::json!({
                        "key": item.inject.key,
                        "reason": item.inject.reason.as_str(),
                        "related": item.inject.related,
                    });
                    if !item.failed_upstream.is_empty() {
                        obj["failedUpstream"] = serde_json::json!(item.failed_upstream.iter().map(|up| serde_json::json!({
                            "label": up.label,
                            "plugin": up.plugin,
                            "category": up.category.as_str(),
                            "startup": up.startup.as_str(),
                            "degraded": up.degraded,
                            "matchedKey": up.matched_key,
                            "message": up.message,
                        })).collect::<Vec<_>>());
                    }
                    obj
                }).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "failed": self.failed,
            "failed_rows": self.failed_rows.iter().map(failed_row_json).collect::<Vec<_>>(),
            "degraded": self.degraded.iter().map(failed_row_json).collect::<Vec<_>>(),
            "persisted_state_errors": self.persisted_state_errors.iter().map(failed_row_json).collect::<Vec<_>>(),
            "close": {
                "status": self.close_report.status.as_str(),
                "still_running": self.close_report.still_running,
                "elapsed_ms": u64::try_from(self.close_report.elapsed.as_millis()).unwrap_or(u64::MAX),
                "errors": self.close_report.errors.iter().map(|err| serde_json::json!({
                    "fiber": err.fiber,
                    "uid": err.uid,
                    "kind": err.kind.as_str(),
                    "message": err.message,
                })).collect::<Vec<_>>(),
            },
        })
    }
}

/// 已启动的运行会话：先装载，调用方决定何时关闭。
pub struct RunSession {
    app: App,
    state: Arc<LoaderState>,
}

impl RunSession {
    pub async fn start(
        config_path: &Path,
        options: RunOptions,
        source: Arc<dyn PluginSource>,
    ) -> Result<Self, RunError> {
        let degrade_persisted = options
            .startup_policy
            .as_ref()
            .is_some_and(|policy| policy.persisted_state() == FailureDisposition::Degrade);
        if !degrade_persisted {
            precheck_config(config_path, &options.patches)?;
        }
        let app = App::new();
        if let Some(policy) = options.lifecycle_policy {
            set_lifecycle_policy_for(&app.root, policy).map_err(RunError::config)?;
        }
        if let Some(policy) = options.startup_policy {
            set_startup_policy_for(&app.root, Some(policy));
        }
        if let Some(allow_list) = options.method_allow_list {
            set_method_allow_list_for(&app.root, Some(allow_list));
        }
        let config = LoaderConfig {
            path: config_path.to_string_lossy().into_owned(),
            patches: options
                .patches
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            plugin_dir: options
                .plugin_dir
                .map(|path| path.to_string_lossy().into_owned()),
            strict: options.strict,
            strict_cycles: false,
            strict_sidecars: options.strict_sidecars,
            hmr: None,
            js_evaluator: None,
            interpolation: InterpolationMode::Builtin,
            dispatch_policy: None,
            host_limits: None,
            dependency_plan: Vec::new(),
        };
        match load_with_source(app.root.clone(), config, source).await {
            Ok(state) => Ok(Self { app, state }),
            Err(err) => {
                let close_report = app.close_with_report(None).await;
                if close_report.status != CloseStatus::Completed {
                    Err(RunError::runtime(format!(
                        "{err}（失败回滚关闭状态: {}，errors={}，still_running={}）",
                        close_report.status.as_str(),
                        close_report.errors.len(),
                        close_report.still_running
                    )))
                } else {
                    Err(RunError::runtime(err.to_string()))
                }
            }
        }
    }

    pub fn mounted_labels(&self) -> Vec<String> {
        self.state.mounted_labels()
    }

    /// 装载后的未就绪诊断（只读；不改变装载状态）。
    pub fn pending_report(&self) -> Vec<PendingRow> {
        self.state.pending_report()
    }

    /// 装载后的未就绪诊断，带同域失败上游关联（只读）。
    pub fn correlated_pending_report(&self) -> Vec<CorrelatedPendingRow> {
        self.state.correlated_pending_report()
    }

    /// 已知失败行结构化列表（只读）。
    pub fn failed_rows(&self) -> Vec<FailedRow> {
        self.state.failed_rows()
    }

    /// 被行级 `Optional` 或 `StartupPolicy` 降级的行列表（只读）。
    pub fn degraded_rows(&self) -> Vec<FailedRow> {
        self.state.degraded_rows()
    }

    /// 持久化状态错误列表（只读）。
    pub fn persisted_state_errors(&self) -> Vec<FailedRow> {
        self.state.persisted_state_errors()
    }

    /// 声明级依赖环路径（只读）。
    pub fn cycles(&self) -> Vec<Vec<String>> {
        self.state.cycle_paths()
    }

    /// 从 `report().capabilities[]` 构造 typed 行；服务方法名必须在
    /// `shutdown` 之前抓取。`iface_specs` 来自同一批挂载行的 provenance。
    fn capability_rows(
        &self,
        rows: &[serde_json::Value],
        iface_specs: &HashMap<String, Option<String>>,
    ) -> Vec<CapabilityRow> {
        rows.iter()
            .map(|row| {
                let label = row["label"]
                    .as_str()
                    .expect("loader capability row must carry a string label")
                    .to_string();
                let services = self
                    .state
                    .fiber_of(&label)
                    .map(|fiber| self.app.store.services_of(&fiber))
                    .unwrap_or_default();
                CapabilityRow {
                    iface_spec_sha256: iface_specs.get(&label).cloned().flatten(),
                    label,
                    plugin: row["plugin"]
                        .as_str()
                        .expect("loader capability row must carry a string plugin")
                        .to_string(),
                    uid: row["uid"]
                        .as_u64()
                        .expect("loader capability row must carry a u64 uid"),
                    sha256: row["sha256"]
                        .as_str()
                        .expect("loader capability row must carry a string sha256")
                        .to_string(),
                    inject: string_list(&row["inject"]),
                    inject_optional: string_list(&row["optionalInject"]),
                    provision: string_list(&row["provision"]),
                    schema: row["schema"].as_str().map(str::to_string),
                    volatile: string_list(&row["volatile"]),
                    services,
                }
            })
            .collect()
    }

    /// 关闭整棵 App 树，返回关闭前的装载面与结构化关闭报告。
    pub async fn shutdown(self) -> RunReport {
        let Self { app, state } = self;
        let mounted = state.mounted_labels();
        let close_report = app.close_with_report(None).await;
        drop(state);
        RunReport {
            mounted,
            close_report,
        }
    }
}

/// 启动会话、等待外部关闭信号、再统一关闭。测试可注入一个立即完成的信号。
pub async fn run_with_source<F>(
    config_path: &Path,
    options: RunOptions,
    source: Arc<dyn PluginSource>,
    shutdown: F,
) -> Result<RunReport, RunError>
where
    F: Future<Output = ()>,
{
    let session = RunSession::start(config_path, options, source).await?;
    shutdown.await;
    Ok(session.shutdown().await)
}

/// 装载后立即抓取诊断并关闭；不等待外部关闭信号。
pub async fn status_with_source(
    config_path: &Path,
    options: RunOptions,
    source: Arc<dyn PluginSource>,
) -> Result<StatusReport, RunError> {
    let session = RunSession::start(config_path, options, source).await?;
    let snapshot = session.state.report();
    let mounted = session.mounted_labels();
    let disabled = string_list(&snapshot["disabled"]);
    let pending = session.pending_report();
    let correlated_pending = session.correlated_pending_report();
    let cycles = session.cycles();
    let failed = string_list(&snapshot["failed"]);
    let failed_rows = session.failed_rows();
    let degraded = session.degraded_rows();
    let persisted_state_errors = session.persisted_state_errors();
    // 用挂载记录的**原始 artifact** 路径读 sidecar：暂存副本的 `.rN` 文件名旁边
    // 没有发布方写的 manifest。sidecar 缺失时保留 `missing/manifest` 状态。
    let provenance: Vec<RowProvenance> = session
        .state
        .mounted_sources()
        .into_iter()
        .map(|(label, artifact)| RowProvenance {
            label,
            provenance: Provenance::from_artifact(artifact),
        })
        .collect();
    let iface_specs: HashMap<String, Option<String>> = provenance
        .iter()
        .map(|row| (row.label.clone(), row.provenance.iface_spec_sha256.clone()))
        .collect();
    // 服务方法名只在活实例上可读：必须在 shutdown 之前抓取。
    let capabilities = session.capability_rows(
        snapshot["capabilities"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        &iface_specs,
    );
    let run_report = session.shutdown().await;
    Ok(StatusReport {
        mounted,
        disabled,
        pending,
        correlated_pending,
        cycles,
        failed,
        failed_rows,
        degraded,
        persisted_state_errors,
        close_report: run_report.close_report,
        provenance,
        capabilities,
    })
}

fn string_list(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 面向 CLI 的 `status`：真宿主磁盘源。
pub async fn status(config_path: &Path, options: RunOptions) -> Result<StatusReport, RunError> {
    status_with_source(config_path, options, disk_source()).await
}

/// 面向 CLI 的运行入口：Enter、Ctrl-C、SIGTERM 或控制台关闭事件触发优雅关闭。
///
/// 不引入 `tokio::signal`：它会在 Windows GNU 工具链上拉入
/// `windows-sys`/`dlltool`，破坏本仓当前的可移植构建。这里用平台最小的
/// 控制台/`signal` FFI，处理器只置一个原子 flag；清理仍走 `App::close`。
pub async fn run(config_path: &Path, options: RunOptions) -> Result<RunReport, RunError> {
    shutdown::reset();
    if let Err(err) = shutdown::install() {
        eprintln!("无法安装关闭信号处理器（仍可按 Enter 关闭）: {err}");
    }
    eprintln!("按 Enter 或 Ctrl-C 关闭…");
    let result = run_with_source(config_path, options, disk_source(), shutdown::wait()).await;
    shutdown::complete();
    result
}

/// 让 `main.rs` 也能用同一套 seam（真宿主用默认的磁盘源）。
pub fn disk_source() -> Arc<dyn PluginSource> {
    Arc::new(cordis_host::loader::DiskPluginSource)
}
