//! 磁盘动态库插件来源 [`DiskPluginSource`]（从 `loader.rs` 归位至 `source/`）。

use super::{
    manifest_path, read_manifest, validate_manifest, LoadFailure, LoadedFile, PluginSource,
    SourceAdmission,
};
use crate::patch::Entry;
use crate::plan::PlanEntrySpec;
use crate::staging::fingerprint;
use crate::{resolve_plugin_path, stage_plugin, LoadedPlugin, StagedFile};
use std::path::PathBuf;
use std::sync::Arc;

/// 真实实现：磁盘上的动态库。预检（ABI 版本、结构尺寸、入口可调用性）全在
/// 动到正在跑的实例之前完成。来源带策略（缺省回落到进程级
/// [`super::active_policy`]）时，artifact 还要先通过 sidecar manifest +
/// allow-list 校验才会被暂存。
pub struct DiskPluginSource;

impl DiskPluginSource {
    /// 装载流水线：准入结论由调用方给定。
    ///
    /// 单独抽出来是因为包装层（[`super::PolicyPluginSource`]）必须能把**自己的**结论交给
    /// 它——`PluginSource::load` 里的 `self` 在内层对象上，读不到外层的策略。
    fn load_with(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
        admission: &SourceAdmission,
    ) -> std::result::Result<LoadedFile, String> {
        self.load_with_classified(entry, search, revision, admission)
            .map_err(|err| err.message)
    }

    fn load_with_classified(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
        admission: &SourceAdmission,
    ) -> std::result::Result<LoadedFile, LoadFailure> {
        let path = resolve_plugin_path(&entry.name, search)
            .map_err(|err| LoadFailure::runtime(err.to_string()))?;
        // P0-1a：有生效的来源策略时，**暂存之前**先验 sidecar manifest 与
        // allow-list。这样未登记 / 被篡改的 artifact 不会产生暂存副本，更不会
        // 走到 `LoadLibrary`/`dlopen`。
        //
        // O9：结论来自来源对象本身（裸源 ⇒ fallback ⇒ 读进程级全局，行为不变）；
        // 包在 `PolicyPluginSource` 里时则是**这个来源**自己的策略，且只读这一次
        // ——暂存与二次校验共用同一份快照。
        let active_policy = admission.resolve().map_err(LoadFailure::source)?;
        if let Some(policy) = &active_policy {
            policy
                .verify_classified(&path)
                .map_err(|err| LoadFailure::new(err.category, err.message))?;
        }
        let source_fingerprint = fingerprint(&path);
        let staged =
            stage_plugin(&path, revision).map_err(|err| LoadFailure::runtime(err.to_string()))?;
        // 二次校验 + 暂存副本 hash：防的是 verify 与 stage 之间的替换窗口。
        let opened = match &active_policy {
            Some(policy) => LoadedPlugin::open_staged_verified_classified(&path, &staged, policy),
            None => LoadedPlugin::open_staged_classified(&staged),
        };
        let plugin = match opened {
            Ok(plugin) => plugin,
            Err(err) => {
                // 打不开的副本永远不会被认领（与 `reload_one` 的预检失败分支同口径）：
                // 立刻销账并删除，否则每次坏 artifact 都在泄漏台账里留下一个 `.rN`
                // （`stagedLeaked` 只增不减）——预检失败必须零副作用。
                drop(StagedFile::new(&staged));
                return Err(LoadFailure::new(err.category, err.message));
            }
        };
        // 预检：ABI 版本、结构尺寸、插件入口可调用性，全在动到正在跑的实例之前完成。
        // （探活失败时 `plugin` 在此 drop：先 FreeLibrary、后删暂存文件——不会泄漏。）
        if !plugin.ping() {
            return Err(LoadFailure::runtime(
                "ABI 探活失败（版本不匹配，或入口无法调用）",
            ));
        }
        Ok(LoadedFile {
            plugin: Arc::new(plugin),
            source: path,
            staged,
            fingerprint: source_fingerprint,
        })
    }

    /// 依赖声明的准入版本（见 [`Self::load_with`]）。
    ///
    /// 与 [`PluginSource::load`] 共用 [`crate::resolve_plugin_path`]，只读 sidecar
    /// manifest，不暂存、不打开动态库。
    ///
    /// 找不到 artifact 时返回 `Ok(None)`：没有 artifact 就不可能有 sidecar，
    /// 这里不该替换 `load` 的逐行错误（`strict=false` 的降级语义保持不变）。
    fn plan_entry_with(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        admission: &SourceAdmission,
    ) -> std::result::Result<Option<PlanEntrySpec>, String> {
        self.plan_entry_with_classified(entry, search, admission)
            .map_err(|err| err.message)
    }

    fn plan_entry_with_classified(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        admission: &SourceAdmission,
    ) -> std::result::Result<Option<PlanEntrySpec>, LoadFailure> {
        let Ok(path) = resolve_plugin_path(&entry.name, search) else {
            return Ok(None);
        };
        let manifest_path = manifest_path(&path);
        if !manifest_path.is_file() {
            return Ok(None);
        }
        // O9：**先解析准入结论，再读 sidecar**。同一条配置在两个环境里必须给出同一个
        // 首错——"未配置策略 / 被策略拒绝"优先于"manifest 无效"，否则运维看到的
        // 究竟是"准入没配"还是"发布方写坏了清单"，会随机器漂移。
        //
        // 与 [`Self::load_with`] 共用**同一个读口**（同一份 `SourceAdmission`），
        // 否则"依赖预检按一种准入、真正装载按另一种"会让结论互相矛盾。
        let active_policy = admission.resolve().map_err(LoadFailure::source)?;
        let manifest = read_manifest(&path).map_err(|err| {
            LoadFailure::integrity(format!(
                "插件 {} (id={}) 的 sidecar manifest {} 无效: {err}",
                entry.name,
                entry.id.as_deref().unwrap_or("<无 id>"),
                manifest_path.display()
            ))
        })?;
        validate_manifest(&manifest).map_err(|err| {
            LoadFailure::integrity(format!(
                "插件 {} (id={}) 的 sidecar manifest 身份无效: {err}",
                entry.name,
                entry.id.as_deref().unwrap_or("<无 id>")
            ))
        })?;
        // 有生效来源策略时，依赖声明也必须先过 artifact/manifest 准入，
        // 不能从未验证的 sidecar 直接做依赖决策。
        if let Some(policy) = &active_policy {
            policy.verify_classified(&path).map_err(|err| {
                LoadFailure::new(
                    err.category,
                    format!(
                        "插件 {} (id={}) 的 sidecar manifest 未通过来源准入: {}",
                        entry.name,
                        entry.id.as_deref().unwrap_or("<无 id>"),
                        err.message
                    ),
                )
            })?;
        }
        Ok(Some(PlanEntrySpec {
            id: manifest.id,
            version: manifest.version,
            provides: manifest.provides,
            requires: manifest.requires,
            optional_requires: manifest.optional_requires,
        }))
    }
}

impl PluginSource for DiskPluginSource {
    fn load(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
    ) -> std::result::Result<LoadedFile, String> {
        self.load_with(entry, search, revision, &self.admission())
    }

    fn load_admitted(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
        admission: &SourceAdmission,
    ) -> std::result::Result<LoadedFile, String> {
        self.load_with(entry, search, revision, admission)
    }

    fn load_classified(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
        admission: &SourceAdmission,
    ) -> std::result::Result<LoadedFile, LoadFailure> {
        self.load_with_classified(entry, search, revision, admission)
    }

    fn plan_entry(
        &self,
        entry: &Entry,
        search: &[PathBuf],
    ) -> std::result::Result<Option<PlanEntrySpec>, String> {
        self.plan_entry_with(entry, search, &self.admission())
    }

    fn plan_entry_admitted(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        admission: &SourceAdmission,
    ) -> std::result::Result<Option<PlanEntrySpec>, String> {
        self.plan_entry_with(entry, search, admission)
    }

    fn plan_entry_classified(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        admission: &SourceAdmission,
    ) -> std::result::Result<Option<PlanEntrySpec>, LoadFailure> {
        self.plan_entry_with_classified(entry, search, admission)
    }
}
