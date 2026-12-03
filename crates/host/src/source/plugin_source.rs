//! 插件来源抽象（[`PluginSource`]）、装载结果与策略包装（从 `loader.rs` 归位至 `source/`）。

use super::{PluginSourcePolicy, SourceAdmission};
use crate::patch::Entry;
use crate::plan::PlanEntrySpec;
use crate::FailureCategory;
use cordis_core::Plugin;
use std::path::PathBuf;
use std::sync::Arc;

/// 带故障分类的装载失败（供 [`PluginSource::load_classified`] 与装载器按类别独立处置）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadFailure {
    pub category: FailureCategory,
    pub message: String,
}

impl LoadFailure {
    pub fn new(category: FailureCategory, message: impl Into<String>) -> Self {
        Self {
            category,
            message: message.into(),
        }
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::new(FailureCategory::RuntimeUnavailable, message)
    }

    pub fn source(message: impl Into<String>) -> Self {
        Self::new(FailureCategory::Source, message)
    }

    pub fn integrity(message: impl Into<String>) -> Self {
        Self::new(FailureCategory::Integrity, message)
    }
}

impl std::fmt::Display for LoadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// 一次成功装载的产物（[`PluginSource`] 的返回）。
pub struct LoadedFile {
    pub plugin: Arc<dyn Plugin>,
    /// 用户提供的插件文件（HMR 指纹用；假实现可以给一个假路径）。
    pub source: PathBuf,
    /// 实际加载的副本（staged `.rN`；假实现同 `source`）。
    pub staged: PathBuf,
    pub fingerprint: Option<(u64, u64)>,
}

/// "一行配置 → 一个可用插件实例"这条链的抽象（M4-1 的 seam）。
///
/// 真实实现是磁盘上的动态库（resolve → stage → open → ping，见 [`super::DiskPluginSource`]）；
/// 测试用假实现直接给 `Arc<dyn Plugin>`——于是隔离域、intercept、label 稳定化
/// 这些**装载层语义**都能在没有动态库的情况下端到端测试。
pub trait PluginSource: Send + Sync {
    fn load(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
    ) -> std::result::Result<LoadedFile, String>;

    /// P1-1：尝试从来源自带的清单（sidecar manifest）收集依赖声明。
    ///
    /// **缺省返回 `Ok(None)`**：不发布清单的来源（假源、内置插件）不参与依赖预检。
    /// 装载器只把这里返回的 `Some` 转成 [`crate::plan::PlanEntry`] 并在挂载前求解；
    /// 它**不是**运行时注入，也不证明插件真的提供了这些服务。
    ///
    /// 准入判定**先于**清单结论：既没有显式来源策略、也没开开发模式时，凡是要读
    /// sidecar 的预检都会以「未配置插件来源策略」失败——manifest 无效/不合法都轮不到报。
    fn plan_entry(
        &self,
        _entry: &Entry,
        _search: &[PathBuf],
    ) -> std::result::Result<Option<PlanEntrySpec>, String> {
        Ok(None)
    }

    /// O9：**这个来源对象**的准入结论。
    ///
    /// 缺省是 [`SourceAdmission::fallback`]——逐字等于今天的进程级语义，
    /// 所以既有实现（含测试里的假源）零改动、行为零变化。想要局部策略就把来源
    /// 包进 [`PolicyPluginSource`]：策略跟着对象走，而不是跟着全局量走。
    fn admission(&self) -> SourceAdmission {
        SourceAdmission::fallback()
    }

    /// O9：用**调用方给定的**准入结论装载。
    ///
    /// 为什么必须有它：`load` 里读的是 `self.admission()`，而包装层的 `self` 是
    /// **内层对象**——策略传不下去。`PolicyPluginSource` 因此调这一条，把
    /// 自己的结论显式交进来。
    ///
    /// **缺省实现忽略参数、逐字等于 [`Self::load`]**：不读全局量的来源（测试假源、
    /// 内置插件）的准入结论本来就与参数无关，所以行为不变。
    ///
    /// # 实现要求
    /// 1. **`load` 会读全局准入的实现必须同时覆写本方法**，并使用**传入的**
    ///    `admission`（而不是自己再读一次 `self.admission()` / 进程级全局）。否则
    ///    包装层、探测（[`crate::probe_capabilities`]）与热重载交进来的结论都会被丢掉，
    ///    同一次操作里"校验按局部策略、打开按全局"又变回两份快照。
    /// 2. **调用方显式传入的结论优先于来源自身的声明**：`load` 传的是
    ///    `self.admission()`；包装层转发的是**外层**的。嵌套包装时最外层的显式
    ///    声明有效，内层不得用自己的结论覆盖它。
    fn load_admitted(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
        _admission: &SourceAdmission,
    ) -> std::result::Result<LoadedFile, String> {
        self.load(entry, search, revision)
    }

    /// 带故障分类的装载入口：默认把 [`Self::load_admitted`] 的错误归类为
    /// [`FailureCategory::RuntimeUnavailable`]。
    ///
    /// [`super::DiskPluginSource`] 与 [`PolicyPluginSource`] 覆写本方法以保留精确的
    /// `Source` / `Integrity` / `RuntimeUnavailable` 分类。
    fn load_classified(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
        admission: &SourceAdmission,
    ) -> std::result::Result<LoadedFile, LoadFailure> {
        self.load_admitted(entry, search, revision, admission)
            .map_err(LoadFailure::runtime)
    }

    /// O9：`plan_entry` 的准入版本，语义与 [`Self::load_admitted`] 相同。
    ///
    /// 依赖声明也要过**同一个**准入结论：否则包装源会一边用局部策略装载、
    /// 一边用别的结论做依赖预检。
    ///
    /// # 实现要求
    /// 与 [`Self::load_admitted`] 的两条一致：`plan_entry` 里会读全局准入的实现
    /// 必须覆写本方法并用传入的 `admission`；调用方显式传入的结论优先于来源自身的
    /// 声明。`plan_entry` 与 `load` 必须**同源**，否则"预检通过、装载被拒"（或反之）
    /// 会变成配置层面的谜题。
    ///
    /// 准入判定同样**先于**清单结论：既没有显式来源策略、也没开开发模式时，凡是要读
    /// sidecar 的预检都会以「未配置插件来源策略」失败——manifest 无效/不合法都轮不到报。
    fn plan_entry_admitted(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        _admission: &SourceAdmission,
    ) -> std::result::Result<Option<PlanEntrySpec>, String> {
        self.plan_entry(entry, search)
    }

    /// 带故障分类的依赖声明读取入口：默认将 [`Self::plan_entry_admitted`] 的错误归类为
    /// [`FailureCategory::RuntimeUnavailable`]。
    ///
    /// [`super::DiskPluginSource`] 与 [`PolicyPluginSource`] 覆写本方法以保留精确的
    /// `Source` / `Integrity` / `RuntimeUnavailable` 分类，使 `strict_sidecars = true`
    /// 依赖预检与行级 `Optional` 及 [`crate::StartupPolicy`] 的独立处置开关保持一致。
    fn plan_entry_classified(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        admission: &SourceAdmission,
    ) -> std::result::Result<Option<PlanEntrySpec>, LoadFailure> {
        self.plan_entry_admitted(entry, search, admission)
            .map_err(LoadFailure::runtime)
    }
}

/// 给一个来源对象套上**局部准入结论**（O9）。
///
/// # 为什么是包装而不是配置项
/// 策略必须跟着**来源对象**走：`PluginSource::load` 的签名里没有 `ctx`，来源本来就
/// 不知道自己在哪个 App 里；而给 `LoaderConfig` 加字段会破坏所有既有字面量构造。
/// 包装层两头都躲开了：`load` / `plan_entry` 转发时把自己的结论经
/// [`PluginSource::load_admitted`] / [`PluginSource::plan_entry_admitted`] 交给内层，
/// 并覆写 [`PluginSource::admission`] 让装载器（`reload_one`、探测）看到同一份结论。
///
/// # 三条硬语义（见 [`SourceAdmission`]）
/// - [`Self::strict`]：显式严格，**忽略**进程级开发标志；
/// - [`Self::dev_unverified`]：只对这个来源放行，**不写**全局标志；
/// - 没有包装的来源仍然是 fallback，逐字等于今天的全局语义。
///
/// # 覆盖面
/// 包装只对**覆写了 `*_admitted`** 的来源有效。只实现 `load` / `plan_entry`
/// 且自己读进程级全局的第三方来源，包装层收紧不了它——转发进去的结论会被它
/// 忽略，`admission()` 也只是多摆一个没人看的声明。
pub struct PolicyPluginSource {
    inner: Arc<dyn PluginSource>,
    admission: SourceAdmission,
}

impl PolicyPluginSource {
    /// 显式严格：artifact 必须过这份 allow-list，全局开发标志不得放宽它。
    pub fn strict(
        inner: Arc<dyn PluginSource>,
        policy: impl Into<Arc<PluginSourcePolicy>>,
    ) -> Self {
        Self {
            inner,
            admission: SourceAdmission::strict(policy),
        }
    }

    /// 显式开发放行：只对这个来源跳过校验，不碰进程级标志。
    pub fn dev_unverified(inner: Arc<dyn PluginSource>) -> Self {
        Self {
            inner,
            admission: SourceAdmission::dev_unverified(),
        }
    }
}

impl PluginSource for PolicyPluginSource {
    fn load(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
    ) -> std::result::Result<LoadedFile, String> {
        self.load_admitted(entry, search, revision, &self.admission)
    }

    fn load_admitted(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
        admission: &SourceAdmission,
    ) -> std::result::Result<LoadedFile, String> {
        // 谁发起这次调用、谁的结论说了算：`load` 传的是自己的，外层包装转发的是
        // 外层的。这一层不再拿自己的覆盖它——嵌套包装时最外层的显式声明有效。
        self.inner.load_admitted(entry, search, revision, admission)
    }

    fn load_classified(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        revision: u64,
        admission: &SourceAdmission,
    ) -> std::result::Result<LoadedFile, LoadFailure> {
        self.inner
            .load_classified(entry, search, revision, admission)
    }

    fn plan_entry(
        &self,
        entry: &Entry,
        search: &[PathBuf],
    ) -> std::result::Result<Option<PlanEntrySpec>, String> {
        self.plan_entry_admitted(entry, search, &self.admission)
    }

    fn plan_entry_admitted(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        admission: &SourceAdmission,
    ) -> std::result::Result<Option<PlanEntrySpec>, String> {
        self.inner.plan_entry_admitted(entry, search, admission)
    }

    fn plan_entry_classified(
        &self,
        entry: &Entry,
        search: &[PathBuf],
        admission: &SourceAdmission,
    ) -> std::result::Result<Option<PlanEntrySpec>, LoadFailure> {
        self.inner.plan_entry_classified(entry, search, admission)
    }

    fn admission(&self) -> SourceAdmission {
        self.admission.clone()
    }
}
