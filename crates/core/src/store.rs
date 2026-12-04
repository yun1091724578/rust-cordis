//! 服务注册表 + 插件注册表 + 事件表 + 隔离域表。
//!
//! # 为什么是"一张表"
//! JS 里 `ReflectService / RegistryService / EventsService / LoggerService` 四个对象
//! 各只有一份，而且**都挂在 root context 上**——子 context 只通过原型链继承到同一个实例。
//! 换句话说它们本来就是"全局单表"。Rust 里直接合成一个 `Store`，由所有 `Context`
//! 共享 `Arc<Store>`：语义完全一致，少了一层间接。
//!
//! # 服务的两种身份
//! - `Impl`：**一个已注册的实现**，键是「隔离域」（不是名字）——
//!   所以同一名字在不同域里可以是不同实现，同域内天然互斥。
//! - `realms`：默认域表，等价 JS 的 `ctx.root[isolate][name] ??= Symbol(name)`。
//!
//! JS 那边还有一张 `props` 表（名字 → 属性种类：service / accessor / mixin），
//! 本实现**刻意没有它**：accessor 与 mixin 已被整体删除（见方案.md 偏离清单 #5），
//! 于是"名字已被声明为服务"这个标记不再携带任何信息——
//! `provide` 的冲突检查直接看 `impls`（与 JS 的 `reflect.ts:189-192` 一致），
//! `set` 的"没 provide 过就不能写"也直接看 `impls`（与 `reflect.ts:164-169` 一致）。

use crate::context::{CallerIdentity, MethodUnauthorized};
use crate::dyn_value::{BoxFuture, Config, Disposable, Dyn, Result};
use crate::event::{self, Args, Filter, Handler, Hook, Mode, Ret};
use crate::fiber::Fiber;
use crate::trace::{TraceRecord, TraceSink};
use crate::{Context, Ctx};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub type RealmId = u32;

/// 服务的就绪谓词：返回 `false` 视为"服务未就绪"，依赖方保持 PENDING。
/// 对应 JS 的 `Service[check]`（`loader` 用它表达"还有 pending 任务"）。
pub type Check = Arc<dyn Fn(&Dyn) -> bool + Send + Sync>;

/// **同步监听器钩子**：`ctx.on` 每次注册前先咨询它们（`internal/listener` 的 Rust 形态，
/// M3-1）。实参 = `(注册者 ctx, 事件名, handler, prepend, global)`；
/// 返回 `Some(disposable)` ⇒ 接管这次注册。
pub type ListenerHook =
    Arc<dyn Fn(&Ctx, &str, &Handler, bool, bool) -> Option<Disposable> + Send + Sync>;

/// **同步读钩子**（`internal/get` 的 Rust 形态，M3-3）：实参 `(读的 ctx, 服务名)`；
/// 返回 `Some(值)` ⇒ 接管这次读取（不再查表）；`None` ⇒ 落回正常解析。
///
/// 上游是 Proxy 陷阱里的 waterfall（`reflect.ts:82`）；Rust 没有 Proxy，
/// 映射到注入检查的读（`Ctx::require` → [`Store::resolve`]）。
pub type GetHook = Arc<dyn Fn(&Ctx, &str) -> Option<Dyn> + Send + Sync>;

/// **同步写钩子**（`internal/set` 的 Rust 形态，M3-3）：实参 `(写的 ctx, 服务名, 新值)`；
/// 返回 `Some(result)` ⇒ 接管这次写入（`Some(Err(..))` 即否决）；`None` ⇒ 走内核的 `set`。
pub type SetHook = Arc<dyn Fn(&Ctx, &str, &Dyn) -> Option<Result<()>> + Send + Sync>;

/// **同步方法调用授权钩子**：由宿主安装在 `Store` 上，在 `call_iface` / `call_iface_stream`
/// 解析与执行之前校验由内核/宿主绑定的 [`CallerIdentity`] 与目标 `(service, method)`。
///
/// 返回 `Ok(())` 放行；返回 `Err(reason)` 拒绝（提供者代码不执行）。
///
/// 实现必须是**纯函数且幂等**的（不应假设单次调用只触发一次钩子：宿主 FFI 入口可能在
/// 分配派发槽位前预检一次，随后内核 `Context::call_iface` 仍会防御性复检）。
pub type CallAuthHook =
    Arc<dyn Fn(&CallerIdentity, &str, &str) -> std::result::Result<(), String> + Send + Sync>;

/// 一个 fiber 注册的**可调用服务**（`provide_iface` 或带 JSON 面的值）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceInfo {
    /// 注册键（`call_iface` 解析用的名字）。
    pub name: String,
    /// 接口版本。
    pub version: u32,
    /// 方法名（排序去重；只有名字，没有参数形状）。
    pub methods: Vec<String>,
}

pub struct Impl {
    pub name: Box<str>,
    /// 内部可变：`ctx.set()` 允许提供者原地换值，而所有依赖者共享同一个 `Impl`，
    /// 所以不能靠替换 `Arc` 来实现（那样依赖者会拿到旧值）。
    pub value: Mutex<Dyn>,
    pub fiber: Weak<Fiber>,
    pub check: Option<Check>,
    /// 注册时实际落入的隔离域。`notify` 必须按它比较，不能再用提供者的
    /// **base ctx** 重新算——在派生 `isolate` ctx 上 `provide` 时两者会不同。
    pub realm: RealmId,
}

impl Impl {
    pub fn new(
        name: Box<str>,
        value: Dyn,
        fiber: Weak<Fiber>,
        check: Option<Check>,
        realm: RealmId,
    ) -> Self {
        Self {
            name,
            value: Mutex::new(value),
            fiber,
            check,
            realm,
        }
    }

    pub fn get(&self) -> Dyn {
        self.value.lock().unwrap().clone()
    }

    /// 提供者 fiber 的 uid，参与依赖方的 epoch 计算。
    /// 提供者一旦重启（uid 变化），所有依赖方的 epoch 变化 → 自动 reload。
    pub fn provider_uid(&self) -> u64 {
        self.fiber.upgrade().map(|f| f.uid()).unwrap_or(u64::MAX)
    }
}

/// 插件依赖声明：`name -> intercept 配置`（`Config::Null` 表示无配置）。
#[derive(Clone, Debug, Default)]
pub struct Inject(pub Vec<(Box<str>, Config)>);

impl Inject {
    pub fn of(names: &[&str]) -> Self {
        Self(names.iter().map(|n| ((*n).into(), Config::Null)).collect())
    }
    pub fn contains(&self, name: &str) -> bool {
        self.0.iter().any(|(n, _)| &**n == name)
    }
    pub fn with(mut self, name: &str, config: Config) -> Self {
        if let Some(slot) = self.0.iter_mut().find(|(n, _)| &**n == name) {
            slot.1 = config;
        } else {
            self.0.push((name.into(), config));
        }
        self
    }
}

/// 插件的注册表身份键。
///
/// 必须区分**显示名**和**身份**：`name` 用于日志与 `fiber.name()`（同名很正常，
/// 比如两行配置都用 `@x/provider`）；`key` 决定"是否共享同一条 Runtime 记录"。
/// JS 用 callback **函数对象**本身当 Map 键，天然带身份；Rust 里必须显式给出来。
/// 绑错这一层会出现最难查的 bug：两个不同的插件塌缩成一条 Runtime，
/// 后挂的实例跑的是先挂实例的 `apply`。
pub type PluginKey = Arc<str>;

/// 生成一个进程内唯一的插件身份键。
///
/// **同一个 `Arc<dyn Plugin>` 的 clone 共享 key**（所以"同一插件挂多个实例"仍然
/// 共享一条 Runtime 记录）；两个独立构造的同名插件各得一把新 key。
pub fn unique_key(name: &str) -> PluginKey {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let sn = COUNTER.fetch_add(1, Ordering::SeqCst);
    Arc::from(format!("{name}#{sn}").as_str())
}

/// 插件。
///
/// 对应 JS 的 `Plugin.Function | Plugin.Constructor | Plugin.Object` 三形态——
/// Rust 里没有"函数即插件对象"的原型魔法，三形态统一收敛为一个 trait，
/// 用 `FnPlugin` 适配器表达。
pub trait Plugin: Send + Sync + 'static {
    /// 诊断用名字（日志、`fiber.name()`）。
    fn name(&self) -> &str;

    /// 注册表身份键。默认实现是"按名字共享"，手写插件通常直接给一个稳定常量
    /// （包名），这样同一包挂多行配置共享一条 Runtime 记录。
    fn key(&self) -> PluginKey {
        Arc::from(self.name())
    }

    /// 可选的插件版本（诊断/身份用，不是 ABI 授权）。
    ///
    /// 默认 `None` = 未声明；loader 与 CLI 只能把它当展示信息，不能据此替代
    /// `abi_version` 的精确匹配或来源策略。
    fn version(&self) -> Option<&str> {
        None
    }

    fn inject(&self) -> Inject {
        Inject::default()
    }

    /// **可选依赖声明**：这个插件声明自己可能消费、但不阻塞激活的服务键。
    ///
    /// 内核在 `Fiber::new` 建表阶段自动写入 `fiber.optional_inject`（与必需 `inject` 冲突时
    /// 必需优先），并在 `internal/plugin` 观察者结束后封闭依赖集合，拒绝运行期扩容。
    /// 预挂载能力清单（`Capabilities` / `inspect` / `loader.report` / `status`）与运行时
    /// `call_iface` / `ctx.require` 共用这一声明源。
    fn optional_inject(&self) -> Vec<String> {
        Vec::new()
    }

    /// **provision 声明**（M5）：这个插件声明自己能安装哪些 key。
    ///
    /// 命名空间与 [`Store::impls_owned_by`] **同一口径**（今天都是裸名；
    /// M6 启用 `<name>@<major>` 时两边一起换，绝不允许只换一边）。
    ///
    /// **默认空 = 不透明**（跳过一切 provision 检查）：既有插件都没有声明，
    /// 把空读成"声明了空集"会让 Def 48（装了未声明的 key）对每个插件报警——
    /// 规则就写在 [`Store::provision_report`] 的构造器旁边，改这里就毁了它。
    /// ABI 插件的声明来自 `PluginDesc.provision`（v1 插件读作"未声明"）。
    fn provision(&self) -> Vec<String> {
        Vec::new()
    }

    /// **配置 schema 声明**（阶段 3）：插件自述的 JSON Schema，供装载前审阅。
    ///
    /// 默认 `None` = 未声明。它只是**展示用元数据**：内核不据此验证配置，
    /// 也不把“声明了 schema”当成批准或授权；真正的配置校验仍走 [`Plugin::validate`]
    /// 或插件自己的 apply 逻辑。
    fn config_schema(&self) -> Option<String> {
        None
    }

    /// 同步的配置校验（JS 的 Standard Schema，且明确拒绝异步校验）。
    fn validate(&self, raw: Config) -> std::result::Result<Config, ValidationError> {
        Ok(raw)
    }

    /// **volatile 声明**（M4-5）：这些路径上的值由内核持有**稳定引用**，
    /// 只差它们的配置变更不会重挂插件。
    ///
    /// 对应上游 schema 里的 `.volatile()` 元数据（`schemastery/src/index.ts:480-483`）：
    /// 路径是**点号对象路径**（`"data"`、`"cache.dir"`），不允许数组下标与动态键
    /// （`validateVolatileSchema` 的理由：那样的路径不固定，"哪些引用要更新"就没有唯一答案）。
    ///
    /// 默认空 ⇒ 这个插件不参与 volatile：配置一变就重挂（安全的那一侧）。
    fn volatile_paths(&self) -> Vec<String> {
        Vec::new()
    }

    /// 把新的 volatile 值推给**正在运行**的实例（M4-5）。
    ///
    /// 原生插件的默认实现是空操作：引用在插件手里，内核直接写引用就够了
    /// （[`VolatileRef::commit`](crate::VolatileRef::commit)）。
    /// **ABI 插件必须覆盖它**：跨边界没有共享引用，只能把新值推过去
    /// （`OP_VOLATILE_APPLY`），由插件更新自己那份副本。
    ///
    /// 返回 `Err` ⇒ 这次提交作废：引用不写、事件不发，装载器把它记成
    /// "实例落后于配置"（与"候选无效"同一处置）。
    fn apply_volatile(&self, ctx: &Ctx, values: &[(String, Config)]) -> Result<()> {
        let _ = (ctx, values);
        Ok(())
    }

    fn apply(&self, ctx: Ctx, config: Config) -> BoxFuture<Result<()>>;
}

/// 给任意插件**加上 provision 声明**（M5）。
///
/// 原生插件没有 ABI 的 `PluginDesc` 字段，声明走这个包装器：
/// ```rust
/// use cordis_core::{plugin_fn, with_provision, BoxFuture, Config, Ctx, Inject, Plugin, Result};
///
/// let apply = |_ctx: Ctx, _cfg: Config| -> BoxFuture<Result<()>> { Box::pin(async { Ok(()) }) };
/// let plugin = with_provision(
///     plugin_fn("tools", Inject::default(), apply),
///     vec!["tools".into()],
/// );
/// assert_eq!(plugin.provision(), vec!["tools".to_string()]);
/// ```
/// ABI 插件不需要它——声明在 desc 里，宿主读进 [`Plugin::provision`]。
pub fn with_provision(plugin: Arc<dyn Plugin>, provision: Vec<String>) -> Arc<dyn Plugin> {
    Arc::new(Provisioned {
        inner: plugin,
        provision,
    })
}

struct Provisioned {
    inner: Arc<dyn Plugin>,
    provision: Vec<String>,
}

impl Plugin for Provisioned {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn version(&self) -> Option<&str> {
        self.inner.version()
    }

    fn key(&self) -> PluginKey {
        self.inner.key()
    }

    fn inject(&self) -> Inject {
        self.inner.inject()
    }

    fn optional_inject(&self) -> Vec<String> {
        self.inner.optional_inject()
    }

    fn provision(&self) -> Vec<String> {
        self.provision.clone()
    }

    fn validate(&self, raw: Config) -> std::result::Result<Config, ValidationError> {
        self.inner.validate(raw)
    }

    fn config_schema(&self) -> Option<String> {
        self.inner.config_schema()
    }

    fn volatile_paths(&self) -> Vec<String> {
        self.inner.volatile_paths()
    }

    fn apply_volatile(&self, ctx: &Ctx, values: &[(String, Config)]) -> Result<()> {
        self.inner.apply_volatile(ctx, values)
    }

    fn apply(&self, ctx: Ctx, config: Config) -> BoxFuture<Result<()>> {
        self.inner.apply(ctx, config)
    }
}

/// 给任意插件**加上可选依赖声明**（与 [`with_provision`] 对称）。
pub fn with_optional_inject(
    plugin: Arc<dyn Plugin>,
    optional_inject: Vec<String>,
) -> Arc<dyn Plugin> {
    Arc::new(OptionalInjected {
        inner: plugin,
        optional_inject,
    })
}

struct OptionalInjected {
    inner: Arc<dyn Plugin>,
    optional_inject: Vec<String>,
}

impl Plugin for OptionalInjected {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn version(&self) -> Option<&str> {
        self.inner.version()
    }

    fn key(&self) -> PluginKey {
        self.inner.key()
    }

    fn inject(&self) -> Inject {
        self.inner.inject()
    }

    fn optional_inject(&self) -> Vec<String> {
        self.optional_inject.clone()
    }

    fn provision(&self) -> Vec<String> {
        self.inner.provision()
    }

    fn validate(&self, raw: Config) -> std::result::Result<Config, ValidationError> {
        self.inner.validate(raw)
    }

    fn config_schema(&self) -> Option<String> {
        self.inner.config_schema()
    }

    fn volatile_paths(&self) -> Vec<String> {
        self.inner.volatile_paths()
    }

    fn apply_volatile(&self, ctx: &Ctx, values: &[(String, Config)]) -> Result<()> {
        self.inner.apply_volatile(ctx, values)
    }

    fn apply(&self, ctx: Ctx, config: Config) -> BoxFuture<Result<()>> {
        self.inner.apply(ctx, config)
    }
}

/// 一个 fiber 的 provision 账（M5）：声明 / 实际安装 / 两边对不上的地方。
///
/// **规则 1（紧挨报告构造器）**：`declared` 为空 = **不透明** = 跳过检查。
/// 既有的原生插件都不声明 provision；若把空读成"声明了空集"，
/// Def 48（装了未声明的 key）会对每一个插件报警，demo 的断言会全红。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvisionReport {
    /// 插件显示名。
    pub plugin: String,
    /// fiber 身份（同一插件挂多行时用来区分）。
    pub uid: u64,
    /// 声明原文序（作者写的顺序有意义）。
    pub declared: Vec<String>,
    /// 实际安装的 key（排序，`impls_owned_by` 来自哈希表）。
    pub installed: Vec<String>,
    /// 可读问题（Def 48 / Def 76）；对得上就是空。
    pub issues: Vec<String>,
}

impl ProvisionReport {
    /// 声明为空 ⇒ 不透明：一切检查都跳过（规则 1 的唯一落点）。
    pub fn is_opaque(&self) -> bool {
        self.declared.is_empty()
    }
}

/// 消息格式与 JS 的 `ValidationError` 对齐：
/// `invalid config:\n  - <msg> (at <path>)`
#[derive(Debug, Clone)]
pub struct ValidationError {
    pub issues: Vec<String>,
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid config:")?;
        for issue in &self.issues {
            write!(f, "\n  - {issue}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationError {}

/// 同步配置校验器（cordis 明确拒绝异步 schema）。
pub type Validator =
    Arc<dyn Fn(Config) -> std::result::Result<Config, ValidationError> + Send + Sync>;
type PluginObserver = Arc<dyn Fn(&Arc<Fiber>) + Send + Sync>;
type CommitObserver = Arc<dyn Fn(&Arc<Fiber>, &Config, bool) + Send + Sync>;
type NamedRealms = HashMap<(Box<str>, Box<str>), RealmId>;

/// 函数式插件：`fn(ctx, config) -> BoxFuture<Result<()>>`
pub struct FnPlugin {
    pub name: &'static str,
    pub key: PluginKey,
    pub inject: Inject,
    pub validator: Option<Validator>,
    pub f: Arc<dyn Fn(Ctx, Config) -> BoxFuture<Result<()>> + Send + Sync>,
}

impl Plugin for FnPlugin {
    fn name(&self) -> &str {
        self.name
    }
    fn key(&self) -> PluginKey {
        self.key.clone()
    }
    fn inject(&self) -> Inject {
        self.inject.clone()
    }
    fn validate(&self, raw: Config) -> std::result::Result<Config, ValidationError> {
        match &self.validator {
            Some(v) => v(raw),
            None => Ok(raw),
        }
    }
    fn apply(&self, ctx: Ctx, config: Config) -> BoxFuture<Result<()>> {
        (self.f)(ctx, config)
    }
}

/// 一条插件的注册记录：同一 key 的所有实例共享它。
pub struct Runtime {
    pub key: PluginKey,
    pub name: String,
    pub plugin: Arc<dyn Plugin>,
    pub fibers: Mutex<Vec<Arc<Fiber>>>,
    /// `delete_plugin` 后标记退役：仍保留至活跃 fiber 全部完成 `DisposeDone` 以便环检测可见，
    /// 但 `runtime_for` 不得把新挂载的同名插件复用进已退役的旧 `Runtime`。
    pub(crate) retired: AtomicBool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

pub type LogSink = Arc<dyn Fn(Level, &str, &str) + Send + Sync>;
type AsyncCommitObserver = Arc<dyn Fn(Arc<Fiber>, Config, bool) -> BoxFuture<()> + Send + Sync>;
type AsyncPluginObserver = Arc<dyn Fn(Arc<Fiber>) -> BoxFuture<()> + Send + Sync>;

type CleanupErrorLog = Mutex<Vec<(u64, crate::fiber::CleanupError)>>;

struct CleanupCollector {
    root_id: u64,
    errors: Weak<CleanupErrorLog>,
}

struct BackgroundCleanupEntry {
    id: u64,
    ancestors: Arc<[u64]>,
    fiber_name: String,
    fiber_uid: u64,
    error: Option<(u64, crate::fiber::CleanupError)>,
}

pub struct Store {
    impls: Mutex<HashMap<RealmId, Arc<Impl>>>,
    realms: Mutex<HashMap<Box<str>, RealmId>>,
    runtimes: Mutex<Vec<Arc<Runtime>>>,
    /// 依赖图变更的全局串行化：插入依赖前先做可达性检查，避免并发插入
    /// 各自看不到对方而形成环。
    pub(crate) dependency_lock: Mutex<()>,
    hooks: Mutex<HashMap<Box<str>, Vec<Arc<Hook>>>>,
    /// **根 fiber 的弱引用**：`ctx → fiber` 也持 `Weak`，根 fiber 的强引用放在
    /// [`crate::App`] 上。这里若持 `Arc` 就会形成 `Store → root_fiber → Store`
    /// 强引用环——空 App 丢弃后整棵对象图仍被吊住。
    root_fiber: Mutex<Option<Weak<Fiber>>>,
    /// `internal/plugin` / `internal/commit` 的观察者。
    ///
    /// # 为什么这两个不走事件总线
    /// `internal/plugin` 必须是**同步**的：loader 要在它里面按配置行追加 `inject`，
    /// 而依赖解析紧接着就要发生（`vendor/loader/src/index.ts:129-135`）。
    /// 把这条链路做成 async 会引入一个"依赖还没追加就算完依赖状态"的竞态窗口。
    /// `internal/commit` 同理——它是"配置被改了就落盘"的同步通知。
    plugin_observers: Mutex<Vec<(u64, PluginObserver)>>,
    async_plugin_dispose_observers: Mutex<Vec<(u64, AsyncPluginObserver)>>,
    commit_observers: Mutex<Vec<(u64, CommitObserver)>>,
    async_commit_observers: Mutex<Vec<(u64, AsyncCommitObserver)>>,
    /// **同步监听器钩子**：`ctx.on` 每次注册前先咨询它们（`internal/listener` 的 Rust 形态）。
    ///
    /// 与事件表不同，这条链是**同步**的：`ctx.on` 本身是同步函数，返回 `Disposable`；
    /// 把它做成 async 事件会让"注册"这个动作无法在同步帧里完成（见方案 §7 M3-1 的 v4 修正）。
    listener_hooks: Mutex<Vec<(u64, ListenerHook)>>,
    /// **同步读/写钩子**（M3-3）：`Ctx::require` / `Ctx::set` 的接管点。
    get_hooks: Mutex<Vec<(u64, GetHook)>>,
    set_hooks: Mutex<Vec<(u64, SetHook)>>,
    /// **具名共享域**表（M4-1）：`(服务名, 标签)` → realm id。只增不减。
    named_realms: Mutex<NamedRealms>,
    next_realm: AtomicU32,
    hook_sn: AtomicU64,
    observer_sn: AtomicU64,
    fiber_sn: AtomicU64,
    log_sink: Mutex<LogSink>,
    /// 逐跳记录出口（ADR 0009）：只在 `App` 上安装一次；未安装时一次原子读。
    trace_sink: OnceLock<Arc<dyn TraceSink>>,
    /// 宿主管理的 `call_iface` / `call_iface_stream` 方法调用授权钩子。
    /// 未安装时仅需一次 `has_call_auth` 原子读（零锁开销）。
    has_call_auth: AtomicBool,
    call_auth_hook: Mutex<Option<CallAuthHook>>,
    /// 宿主管理的 Fail-Closed 调用拦截器链（ADR 0014 平面二）；未安装时一次原子读跳过。
    has_call_interceptors: AtomicBool,
    call_interceptors: Mutex<Vec<Arc<dyn crate::CallInterceptor>>>,
    /// 内核原生调用 Span ID 分配器（最高位固定为 1，与 T2 `dispatch_id` 空间隔离）。
    next_native_call_id: AtomicU64,
    /// 生命周期三段等待预算（apply / drain / dispose；缺省全 `None`）。
    lifecycle_policy: Mutex<crate::fiber::LifecyclePolicy>,
    /// 活动中的关闭报告收集器（弱引用，报告返回后自动过期清理）。
    cleanup_collectors: Mutex<Vec<CleanupCollector>>,
    cleanup_error_sn: AtomicU64,
    /// 因等待预算到期而被移交到后台继续收尾的清理任务台账（例如保活中的动态库排水）。
    background_cleanups: Mutex<Vec<BackgroundCleanupEntry>>,
    background_cleanup_sn: AtomicU64,
    background_cleanup_notify: tokio::sync::Notify,
    /// 按类型擦除的 per-App（per-Store）扩展槽：供上层宿主存放 App 级策略，随 `Store` 自动释放。
    extensions: Mutex<HashMap<std::any::TypeId, Arc<dyn std::any::Any + Send + Sync>>>,
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Store {
    pub fn new() -> Self {
        let store = Self {
            impls: Mutex::new(HashMap::new()),
            realms: Mutex::new(HashMap::new()),
            runtimes: Mutex::new(Vec::new()),
            dependency_lock: Mutex::new(()),
            hooks: Mutex::new(HashMap::new()),
            root_fiber: Mutex::new(None),
            plugin_observers: Mutex::new(Vec::new()),
            async_plugin_dispose_observers: Mutex::new(Vec::new()),
            commit_observers: Mutex::new(Vec::new()),
            async_commit_observers: Mutex::new(Vec::new()),
            listener_hooks: Mutex::new(Vec::new()),
            get_hooks: Mutex::new(Vec::new()),
            set_hooks: Mutex::new(Vec::new()),
            named_realms: Mutex::new(HashMap::new()),
            next_realm: AtomicU32::new(1),
            hook_sn: AtomicU64::new(1),
            observer_sn: AtomicU64::new(1),
            fiber_sn: AtomicU64::new(1),
            log_sink: Mutex::new(Arc::new(|level, name, msg| {
                eprintln!("[{level:?}] {name}: {msg}");
            })),
            trace_sink: OnceLock::new(),
            has_call_auth: AtomicBool::new(false),
            call_auth_hook: Mutex::new(None),
            has_call_interceptors: AtomicBool::new(false),
            call_interceptors: Mutex::new(Vec::new()),
            next_native_call_id: AtomicU64::new(1),
            lifecycle_policy: Mutex::new(crate::fiber::LifecyclePolicy::default()),
            cleanup_collectors: Mutex::new(Vec::new()),
            cleanup_error_sn: AtomicU64::new(1),
            background_cleanups: Mutex::new(Vec::new()),
            background_cleanup_sn: AtomicU64::new(1),
            background_cleanup_notify: tokio::sync::Notify::new(),
            extensions: Mutex::new(HashMap::new()),
        };
        // 内置监听器钩子（上游 `events.ts:54-58` 的那个 `internal/listener` 监听器）：
        // 把**非全局**的 `internal/update` 注册路由进 fiber 自己的钩子链——
        // "行内钩子只对本 fiber 生效、随 fiber 卸载自动摘除"就是从这一条来的。
        store.listener_hooks.lock().unwrap().push((
            0,
            Arc::new(
                |ctx: &Ctx, name: &str, handler: &Handler, prepend: bool, global: bool| {
                    if name == crate::event::INTERNAL_UPDATE && !global {
                        return Some(ctx.fiber().push_hook(name, handler.clone(), prepend));
                    }
                    None
                },
            ),
        ));
        store
    }

    pub fn set_log_sink(&self, sink: LogSink) {
        let old = std::mem::replace(&mut *self.log_sink.lock().unwrap(), sink);
        drop(old);
    }

    /// 设置本 `App` / `Store` 的生命周期等待预算（apply / drain / dispose）。
    ///
    /// 按 `Store` 隔离，不影响同进程内的其他 `App`；缺省全部 `None`（不设上限）。
    /// 任一项传入 `Some(0)` 会返回 `Err` 且不改动当前生效配置。
    pub fn set_lifecycle_policy(
        &self,
        policy: crate::fiber::LifecyclePolicy,
    ) -> std::result::Result<(), String> {
        policy.validate()?;
        *self.lifecycle_policy.lock().unwrap() = policy;
        Ok(())
    }

    /// 读取本 `App` / `Store` 当前的生命周期等待预算。
    pub fn lifecycle_policy(&self) -> crate::fiber::LifecyclePolicy {
        *self.lifecycle_policy.lock().unwrap()
    }

    /// 写入一条按类型隔离的 per-App 扩展值（随 `Store` 释放，替代进程级裸指针表）。
    pub fn set_extension<T: Send + Sync + 'static>(&self, value: T) {
        let old = self
            .extensions
            .lock()
            .unwrap()
            .insert(std::any::TypeId::of::<T>(), Arc::new(value));
        drop(old);
    }

    /// 移除指定类型的 per-App 扩展值。
    pub fn remove_extension<T: Send + Sync + 'static>(&self) {
        let old = self
            .extensions
            .lock()
            .unwrap()
            .remove(&std::any::TypeId::of::<T>());
        drop(old);
    }

    /// 读取指定类型的 per-App 扩展值副本。
    pub fn extension<T: Clone + Send + Sync + 'static>(&self) -> Option<T> {
        self.extensions
            .lock()
            .unwrap()
            .get(&std::any::TypeId::of::<T>())
            .and_then(|v| v.downcast_ref::<T>())
            .cloned()
    }

    /// 安装或清除宿主管理的方法调用授权钩子（作用于本 `Store` 上的 `call_iface` 与 `call_iface_stream`）。
    pub fn set_call_auth_hook(&self, hook: Option<CallAuthHook>) {
        let old = {
            let mut slot = self.call_auth_hook.lock().unwrap();
            let enabled = hook.is_some();
            let old = std::mem::replace(&mut *slot, hook);
            self.has_call_auth.store(enabled, Ordering::Release);
            old
        };
        drop(old);
    }

    /// 本 `Store` 当前是否安装了方法调用授权钩子（热路径单次原子读）。
    pub fn has_call_auth_hook(&self) -> bool {
        self.has_call_auth.load(Ordering::Acquire)
    }

    pub(crate) fn add_call_interceptor(&self, interceptor: Arc<dyn crate::CallInterceptor>) {
        let mut guard = self.call_interceptors.lock().unwrap();
        guard.push(interceptor);
        self.has_call_interceptors.store(true, Ordering::Release);
    }

    pub(crate) fn has_call_interceptors(&self) -> bool {
        self.has_call_interceptors.load(Ordering::Acquire)
    }

    pub(crate) fn call_interceptors_snapshot(&self) -> Vec<Arc<dyn crate::CallInterceptor>> {
        self.call_interceptors.lock().unwrap().clone()
    }

    pub(crate) fn alloc_native_call_id(&self) -> u64 {
        const NATIVE_CALL_ID_BIT: u64 = 1u64 << 63;
        let seq = self.next_native_call_id.fetch_add(1, Ordering::Relaxed) & !NATIVE_CALL_ID_BIT;
        let non_zero = if seq == 0 { 1 } else { seq };
        NATIVE_CALL_ID_BIT | non_zero
    }

    /// 按本 `Store` 当前的授权钩子校验由宿主绑定的调用方身份与 `(service, method)`。
    ///
    /// 授权钩子内部 panic 时按 fail-closed 拒绝，绝不放行。
    pub fn authorize_call(
        &self,
        caller: &CallerIdentity,
        service: &str,
        method: &str,
    ) -> std::result::Result<(), Box<MethodUnauthorized>> {
        if !self.has_call_auth.load(Ordering::Acquire) {
            return Ok(());
        }
        let hook = self.call_auth_hook.lock().unwrap().clone();
        let Some(hook) = hook else {
            return Ok(());
        };
        let decision = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hook(caller, service, method)
        }));
        match decision {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => Err(Box::new(MethodUnauthorized {
                caller: caller.clone(),
                service: service.to_string(),
                method: method.to_string(),
                reason,
            })),
            Err(payload) => Err(Box::new(MethodUnauthorized {
                caller: caller.clone(),
                service: service.to_string(),
                method: method.to_string(),
                reason: format!(
                    "调用授权策略执行 panic（fail-closed）: {}",
                    crate::panic_message(&*payload)
                ),
            })),
        }
    }

    pub(crate) fn next_cleanup_error_seq(&self) -> u64 {
        self.cleanup_error_sn.fetch_add(1, Ordering::SeqCst)
    }

    pub(crate) fn attach_cleanup_collector(&self, root_id: u64, errors: Weak<CleanupErrorLog>) {
        let mut collectors = self.cleanup_collectors.lock().unwrap();
        collectors.retain(|entry| entry.errors.strong_count() > 0);
        collectors.push(CleanupCollector { root_id, errors });
    }

    pub(crate) fn broadcast_cleanup_error(
        &self,
        ancestors: &[u64],
        seq: u64,
        error: &crate::fiber::CleanupError,
    ) {
        let targets: Vec<Arc<CleanupErrorLog>> = {
            let mut collectors = self.cleanup_collectors.lock().unwrap();
            collectors.retain(|entry| entry.errors.strong_count() > 0);
            collectors
                .iter()
                .filter(|entry| ancestors.contains(&entry.root_id))
                .filter_map(|entry| entry.errors.upgrade())
                .collect()
        };
        for target in targets {
            target.lock().unwrap().push((seq, error.clone()));
        }
    }

    pub(crate) fn register_background_cleanup(
        self: &Arc<Self>,
        ancestors: Arc<[u64]>,
        fiber_name: String,
        fiber_uid: u64,
        error: Option<(u64, crate::fiber::CleanupError)>,
    ) -> crate::fiber::BackgroundCleanupGuard {
        let id = self.background_cleanup_sn.fetch_add(1, Ordering::SeqCst);
        self.background_cleanups
            .lock()
            .unwrap()
            .push(BackgroundCleanupEntry {
                id,
                ancestors,
                fiber_name,
                fiber_uid,
                error,
            });
        crate::fiber::BackgroundCleanupGuard::new(Arc::clone(self), id)
    }

    pub(crate) fn set_background_cleanup_error(
        &self,
        id: u64,
        seq: u64,
        error: crate::fiber::CleanupError,
    ) {
        let mut list = self.background_cleanups.lock().unwrap();
        if let Some(entry) = list.iter_mut().find(|entry| entry.id == id) {
            entry.error = Some((seq, error));
        }
    }

    pub(crate) fn finish_background_cleanup(&self, id: u64) {
        {
            let mut list = self.background_cleanups.lock().unwrap();
            list.retain(|entry| entry.id != id);
        }
        self.background_cleanup_notify.notify_waiters();
    }

    /// 当前仍在后台运行的延后清理任务数（例如排水超时后继续等待原生调用退出并保活动态库的任务）。
    pub fn pending_background_cleanups(&self) -> usize {
        self.background_cleanups.lock().unwrap().len()
    }

    pub(crate) fn pending_background_cleanups_under(&self, root_id: u64) -> usize {
        self.background_cleanups
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.ancestors.contains(&root_id))
            .count()
    }

    /// 原子抓取本子树当前仍在后台进行的清理任务数量与对应诊断错误，
    /// 确保 `still_running == true` 时即便超时早于本次关闭发生，报告也不会出现空 `errors`。
    pub(crate) fn background_cleanups_snapshot_under(
        &self,
        root_id: u64,
    ) -> (usize, Vec<(u64, crate::fiber::CleanupError)>) {
        let list = self.background_cleanups.lock().unwrap();
        let mut count = 0usize;
        let mut errors = Vec::new();
        for entry in list
            .iter()
            .filter(|entry| entry.ancestors.contains(&root_id))
        {
            count += 1;
            if let Some((seq, err)) = &entry.error {
                errors.push((*seq, err.clone()));
            } else {
                errors.push((
                    0,
                    crate::fiber::CleanupError {
                        fiber: entry.fiber_name.clone(),
                        uid: entry.fiber_uid,
                        kind: crate::fiber::CleanupErrorKind::Timeout,
                        message: format!(
                            "fiber `{}#{}` 仍有后台清理任务尚未完成",
                            entry.fiber_name, entry.fiber_uid
                        ),
                    },
                ));
            }
        }
        (count, errors)
    }

    /// 等待本 `Store` 中全部被移交到后台的延后清理任务结束。
    pub async fn wait_background_cleanups(&self) {
        loop {
            let notified = self.background_cleanup_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.pending_background_cleanups() == 0 {
                return;
            }
            notified.await;
        }
    }

    pub(crate) async fn wait_background_cleanups_except(&self, skip_id: u64) {
        loop {
            let notified = self.background_cleanup_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let remaining = self
                .background_cleanups
                .lock()
                .unwrap()
                .iter()
                .filter(|entry| entry.id != skip_id)
                .count();
            if remaining == 0 {
                return;
            }
            notified.await;
        }
    }

    pub(crate) async fn wait_background_cleanups_under(&self, root_id: u64) {
        loop {
            let notified = self.background_cleanup_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.pending_background_cleanups_under(root_id) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// 安装逐跳记录出口。只允许安装一次；返回是否安装成功。
    ///
    /// 入口在 `App` 上而不是 `Store` 的公开方法：`Context::store` 是公开字段，
    /// 插件能读到它；不提供可替换/可摘除的 sink 槽。
    pub(crate) fn install_trace_sink(&self, sink: Arc<dyn TraceSink>) -> bool {
        self.trace_sink.set(sink).is_ok()
    }

    /// 记录出口是否已安装。宿主在没有 sink 时跳过身份快照的构造（只是多一次原子读）。
    pub fn has_trace_sink(&self) -> bool {
        self.trace_sink.get().is_some()
    }

    /// 写出一个逐跳记录；未安装 sink 时只做一次原子读。
    ///
    /// **T1 插件可以调用本方法伪造记录**（编译进宿主的受信域，见 ADR 0009 §2.2）；
    /// T2 无法经 ABI 触达。防伪造不在 0.1 的安全承诺内。
    ///
    /// sink 的 panic 会被截获并丢弃这一条记录，不会打穿宿主任务（与 log sink
    /// 同一处置：记录出口是宿主注入的第三方代码）。
    pub fn record_trace(&self, record: TraceRecord) {
        if let Some(sink) = self.trace_sink.get() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sink.record(record);
            }))
            .is_err()
            {
                eprintln!("[cordis] trace sink 在记录时 panic（已截获并丢弃该条记录）");
            }
        }
    }

    pub fn log(&self, level: Level, name: &str, message: &str) {
        let sink = self.log_sink.lock().unwrap().clone();
        sink(level, name, message);
    }

    pub fn next_fiber_uid(&self) -> u64 {
        self.fiber_sn.fetch_add(1, Ordering::SeqCst)
    }

    /// 分配一个新的隔离域标识。
    pub fn alloc_realm(&self) -> RealmId {
        self.next_realm.fetch_add(1, Ordering::SeqCst)
    }

    /// **具名共享域**：`(服务名, 标签)` → 稳定的 realm id（M4-1）。
    ///
    /// `isolate: {svc: "<label>"}` 的两行因此共享同一个域，能互相看见对方的 `svc`。
    ///
    /// **不回收**（与默认域一致，P2-14 的 v4 决策）：域是"服务地址"的一部分，
    /// 回收它会让两代插件意外共享或失去隔离。增长用 [`Store::named_realm_count`] 观测，
    /// 装载器把它放进 `loader.report`。
    pub fn named_realm(&self, name: &str, label: &str) -> RealmId {
        let mut realms = self.named_realms.lock().unwrap();
        if let Some(realm) = realms.get(&(name.into(), label.into())) {
            return *realm;
        }
        let realm = self.next_realm.fetch_add(1, Ordering::SeqCst);
        realms.insert((name.into(), label.into()), realm);
        realm
    }

    /// 具名共享域的数量（只增不减）。
    pub fn named_realm_count(&self) -> usize {
        self.named_realms.lock().unwrap().len()
    }

    /// **默认域**表的条数（M4-6）：`name → 默认域 id` 的映射，同样只增不减。
    ///
    /// 与 [`Store::named_realm_count`] 一起构成"域在长吗"的完整观测面
    /// （P2-14 的 v4 决策：两张表都**不回收**，增长本身就是信号）。
    /// 默认域是"没声明 isolate 的服务地址"——每个名字第一次被用到时就落进这张表。
    pub fn default_realm_count(&self) -> usize {
        self.realms.lock().unwrap().len()
    }

    /// 按域取实现。域由 `realm_of` 从名字 + 上下文算出。
    pub fn lookup(&self, realm: RealmId) -> Option<Arc<Impl>> {
        self.impls.lock().unwrap().get(&realm).cloned()
    }

    /// 只读地查一个 key 在当前上下文里的实现；**不分配 realm**。
    ///
    /// 诊断专用：`realm_of` 会为未知名字插入一条默认域映射，不适合只读路径。
    pub(crate) fn lookup_visible(&self, ctx: &Ctx, name: &str) -> Option<Arc<Impl>> {
        let realm = ctx
            .isolate
            .get(name)
            .copied()
            .or_else(|| self.realms.lock().unwrap().get(name).copied())?;
        self.lookup(realm)
    }

    /// 全局注册表里与 `missing` 同 base 的 key（升序去重）。
    ///
    /// 只用于 pending 诊断的“是不是版本写错了”提示；不检查 isolate 可见性。
    pub(crate) fn related_service_keys(&self, missing: &str) -> Vec<String> {
        let base = missing.split('@').next().unwrap_or(missing);
        let mut keys: Vec<String> = self
            .impls
            .lock()
            .unwrap()
            .values()
            .map(|impl_| impl_.name.to_string())
            .filter(|key| key.as_str() == missing || key.split('@').next() == Some(base))
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }

    /// 从全局候选里筛出当前上下文**可见**的 key（保持候选顺序）。
    ///
    /// 调用方已经拿到 [`Store::related_service_keys`] 的结果时用它，避免
    /// 为每个缺失键重复扫描全局注册表。
    pub(crate) fn visible_keys(&self, ctx: &Ctx, candidates: &[String]) -> Vec<String> {
        candidates
            .iter()
            .filter(|key| self.lookup_visible(ctx, key).is_some())
            .cloned()
            .collect()
    }

    /// 同步观察"新 fiber 诞生 / fiber 被处置"。
    pub fn on_plugin<F>(self: &Arc<Self>, ctx: &Ctx, observer: F) -> crate::Disposable
    where
        F: Fn(&Arc<Fiber>) + Send + Sync + 'static,
    {
        let store = self.clone();
        let observer: PluginObserver = Arc::new(observer);
        ctx.fiber().effect(move |_| {
            let sn = store.observer_sn.fetch_add(1, Ordering::SeqCst);
            store.plugin_observers.lock().unwrap().push((sn, observer));
            let store2 = store.clone();
            crate::Disposable::sync(move || {
                let removed = remove_by_sn(&store2.plugin_observers, sn);
                drop(removed);
            })
        })
    }

    /// 同步观察"插件配置被提交"（loader 靠它把改动写回配置文件）。
    ///
    /// `no_save` 是 M3-1 起新增的载荷：`internal/commit` **总是**发出（含
    /// `update_with(config, true)`），观察者自己决定"只推进内存记录"还是"也写盘"。
    /// 上游是干脆不发 commit（`fiber.ts:491` 的 `!noSave`）——那是两通道做法，
    /// 这里是单通道 + 载荷（附录 A 记录）。
    pub fn on_commit<F>(self: &Arc<Self>, ctx: &Ctx, observer: F) -> crate::Disposable
    where
        F: Fn(&Arc<Fiber>, &Config, bool) + Send + Sync + 'static,
    {
        let store = self.clone();
        let observer: CommitObserver = Arc::new(observer);
        ctx.fiber().effect(move |_| {
            let sn = store.observer_sn.fetch_add(1, Ordering::SeqCst);
            store.commit_observers.lock().unwrap().push((sn, observer));
            let store2 = store.clone();
            crate::Disposable::sync(move || {
                let removed = remove_by_sn(&store2.commit_observers, sn);
                drop(removed);
            })
        })
    }

    /// 异步观察“插件配置被提交”（例如 loader 将阻塞磁盘落盘移交 `spawn_blocking`）。
    ///
    /// 在同步 `on_commit` 之后、仍在 `Fiber::update_with` 的提交临界区内被 await，
    /// 既保证 `update().await` 返回时落盘已完成，又不阻塞 Tokio async worker 线程。
    pub fn on_commit_async<F>(self: &Arc<Self>, ctx: &Ctx, observer: F) -> crate::Disposable
    where
        F: Fn(Arc<Fiber>, Config, bool) -> BoxFuture<()> + Send + Sync + 'static,
    {
        let store = self.clone();
        let observer: AsyncCommitObserver = Arc::new(observer);
        ctx.fiber().effect(move |_| {
            let sn = store.observer_sn.fetch_add(1, Ordering::SeqCst);
            store
                .async_commit_observers
                .lock()
                .unwrap()
                .push((sn, observer));
            let store2 = store.clone();
            crate::Disposable::sync(move || {
                let removed = remove_by_sn(&store2.async_commit_observers, sn);
                drop(removed);
            })
        })
    }

    /// 异步观察“插件被处置收尾”（例如 loader 在插件自我卸载时将阻塞磁盘落盘移交 `spawn_blocking`）。
    ///
    /// 在 `Fiber::finish_dispose` 中被 await（位于 `dispose()` 返回之前），
    /// 既保证 `fiber.dispose().await` 返回时落盘已完成，又不阻塞 Tokio async worker 线程。
    pub fn on_plugin_dispose_async<F>(self: &Arc<Self>, ctx: &Ctx, observer: F) -> crate::Disposable
    where
        F: Fn(Arc<Fiber>) -> BoxFuture<()> + Send + Sync + 'static,
    {
        let store = self.clone();
        let observer: AsyncPluginObserver = Arc::new(observer);
        ctx.fiber().effect(move |_| {
            let sn = store.observer_sn.fetch_add(1, Ordering::SeqCst);
            store
                .async_plugin_dispose_observers
                .lock()
                .unwrap()
                .push((sn, observer));
            let store2 = store.clone();
            crate::Disposable::sync(move || {
                let removed = remove_by_sn(&store2.async_plugin_dispose_observers, sn);
                drop(removed);
            })
        })
    }

    pub(crate) fn fire_plugin(&self, fiber: &Arc<Fiber>) {
        let observers: Vec<_> = self
            .plugin_observers
            .lock()
            .unwrap()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for observer in observers {
            observer(fiber);
        }
    }

    pub(crate) async fn fire_plugin_dispose_async(&self, fiber: &Arc<Fiber>) {
        let observers: Vec<_> = self
            .async_plugin_dispose_observers
            .lock()
            .unwrap()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for observer in observers {
            let fut = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer(fiber.clone())
            })) {
                Ok(fut) => fut,
                Err(payload) => {
                    let msg = format!(
                        "on_plugin_dispose_async 观察者构造阶段 panic: {}",
                        crate::panic_message(&*payload)
                    );
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.log(Level::Error, &fiber.name(), &msg);
                    }));
                    continue;
                }
            };
            if let Err(payload) = crate::fiber::CatchPanic::new(fut).await {
                let msg = format!(
                    "on_plugin_dispose_async 观察者 panic: {}",
                    crate::panic_message(&*payload)
                );
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.log(Level::Error, &fiber.name(), &msg);
                }));
            }
        }
    }

    pub(crate) fn fire_commit(&self, fiber: &Arc<Fiber>, config: &Config, no_save: bool) {
        let observers: Vec<_> = self
            .commit_observers
            .lock()
            .unwrap()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for observer in observers {
            observer(fiber, config, no_save);
        }
    }

    pub(crate) async fn fire_commit_async(
        &self,
        fiber: &Arc<Fiber>,
        config: &Config,
        no_save: bool,
    ) {
        let observers: Vec<_> = self
            .async_commit_observers
            .lock()
            .unwrap()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for observer in observers {
            observer(fiber.clone(), config.clone(), no_save).await;
        }
    }

    /// 注册一个由**内核自己**拥有的全局钩子（不挂 fiber、不可摘除）。
    ///
    /// 只有内置监听器用它（`App::new` 里那条把行内钩子拼到链首的 prepend 钩子）。
    /// 普通代码请用 `Ctx::on_with`。
    pub(crate) fn builtin_hook(
        &self,
        ctx: &Ctx,
        name: &str,
        handler: Handler,
        global: bool,
        prepend: bool,
    ) {
        let sn = self.hook_sn.fetch_add(1, Ordering::SeqCst);
        let hook = Arc::new(event::owned_weak(ctx, handler, global, sn));
        let mut hooks = self.hooks.lock().unwrap();
        let list = hooks.entry(name.into()).or_default();
        if prepend {
            list.insert(0, hook);
        } else {
            list.push(hook);
        }
    }

    // ---------------------------------------------------------------- 隔离域

    /// 等价 JS 的 `ctx[symbols.isolate][name]` 沿原型链查表，查不到则落到
    /// `root[isolate][name] ??= Symbol(name)` 建立的全域默认域。
    pub fn realm_of(&self, ctx: &Context, name: &str) -> RealmId {
        if let Some(realm) = ctx.isolate.get(name) {
            return *realm;
        }
        let mut realms = self.realms.lock().unwrap();
        if let Some(realm) = realms.get(name) {
            return *realm;
        }
        let realm = self.next_realm.fetch_add(1, Ordering::SeqCst);
        realms.insert(name.into(), realm);
        realm
    }

    // ------------------------------------------------------------ 服务解析

    /// 服务解析：**从请求者 fiber 沿父链向上冒泡**，这是 cordis 依赖注入的全部算法。
    ///
    /// 逐条对应 `core/src/reflect.ts:79-96`：
    /// 0. **无 fiber 的定义点**（root、或宿主侧的基础设施上下文）直接读全局表，
    ///    不做注入检查——它根本没有 `inject` 可声明（`reflect.ts:79-81` 的原话是
    ///    "a fiber-less def site cannot declare `inject` at all, so it keeps the
    ///    unchecked root access"）。少了这一条，`root.get('loader.report')`
    ///    这种写法就会莫名其妙地失败。
    /// 1. 本 fiber 已解析到该实现 → 返回；
    /// 2. 该名字在自己的 `inject` 里但没解析到 → "不能读未就绪的必需服务"；
    /// 3. 走到无 fiber 的根 → "没有声明 inject 就不能读属性"；
    /// 4. 跨了隔离域边界 → 拒绝。
    ///
    /// 解析服务：先检查必需依赖声明，再沿当前隔离域逐级查 `committed`。
    pub fn resolve(&self, ctx: &Ctx, name: &str) -> std::result::Result<Dyn, ResolveError> {
        self.resolve_with_owner(ctx, name).map(|(value, _)| value)
    }

    /// 解析服务并一并返回提供方 fiber（供 T1 `TraceSink` 归因与 `CallContext` 取消级联）。
    pub(crate) fn resolve_with_owner(
        &self,
        ctx: &Ctx,
        name: &str,
    ) -> std::result::Result<(Dyn, Option<Arc<Fiber>>), ResolveError> {
        let initial_fiber = match ctx.fiber_opt() {
            Some(fiber) => {
                // 即使外部仍持有 `Arc<Fiber>`，已处置完（`FiberState::Disposed`）的陈旧上下文也必须 fail-closed；
                // `Unloading` 阶段仍允许本 fiber 的 disposer 读取 `self.committed`。
                if fiber.state() == crate::fiber::FiberState::Disposed {
                    return Err(ResolveError::Inactive(name.into()));
                }
                if fiber.runtime.is_none() {
                    return self
                        .try_get_with_owner(ctx, name, false)
                        .ok_or_else(|| ResolveError::NoInject(name.into()));
                }
                fiber
            }
            None => {
                if ctx.has_attached_fiber() {
                    // 曾绑定过 fiber 但 fiber 已被处置释放：fail-closed，不能回退到无约束根读。
                    return Err(ResolveError::Inactive(name.into()));
                }
                return self
                    .try_get_with_owner(ctx, name, false)
                    .ok_or_else(|| ResolveError::NoInject(name.into()));
            }
        };
        // M3-3：`internal/get` 的 Rust 形态——**查表之前**先咨询读钩子链。
        // 任一钩子返回 `Some` 即接管这次读取（含跳过注入检查——与上游一致：
        // waterfall 包住了做检查的那段 tail，`reflect.ts:82`）。
        let get_hooks: Vec<GetHook> = self
            .get_hooks
            .lock()
            .unwrap()
            .iter()
            .map(|(_, h)| h.clone())
            .collect();
        for hook in get_hooks {
            if let Some(value) = hook(ctx, name) {
                return Ok((value, None));
            }
        }
        // 可选依赖不进入 committed 快照（不参与激活判定），因此不能按必需依赖
        // 的“声明处停住”逻辑处理：直接按全局服务表探测，缺席时回报 Inactive。
        if initial_fiber.declares_optional_inject(name) && !initial_fiber.declares_inject(name) {
            return self
                .try_get_with_owner(ctx, name, true)
                .ok_or_else(|| ResolveError::Inactive(name.into()));
        }
        let realm = self.realm_of(ctx, name);
        let mut fiber = initial_fiber;
        loop {
            if let Some(impl_) = fiber.committed(name, realm) {
                let owner = impl_.fiber.upgrade();
                return Ok((impl_.get(), owner));
            }
            if fiber.declares_inject(name) {
                return Err(ResolveError::Inactive(name.into()));
            }
            if fiber.runtime.is_none() {
                return Err(ResolveError::NoInject(name.into()));
            }
            let Some(parent) = fiber.parent_ctx() else {
                return Err(ResolveError::NoInject(name.into()));
            };
            if self.realm_of(&parent, name) != realm {
                return Err(ResolveError::OutOfRealm(name.into()));
            }
            match parent.fiber_opt() {
                Some(next) => fiber = next,
                None => return Err(ResolveError::NoInject(name.into())),
            }
        }
    }

    /// 宽容读：等价 JS 的 `ctx.get(name)`（`strict=false` 时不要求提供者 ACTIVE）。
    pub fn try_get(&self, ctx: &Ctx, name: &str, strict: bool) -> Option<Dyn> {
        self.try_get_with_owner(ctx, name, strict)
            .map(|(value, _)| value)
    }

    fn try_get_with_owner(
        &self,
        ctx: &Ctx,
        name: &str,
        strict: bool,
    ) -> Option<(Dyn, Option<Arc<Fiber>>)> {
        let realm = self.realm_of(ctx, name);
        let impl_ = self.impls.lock().unwrap().get(&realm).cloned()?;
        let owner_fiber = impl_.fiber.upgrade();
        if strict {
            let active = owner_fiber
                .as_ref()
                .map(|f| f.state() == crate::fiber::FiberState::Active)
                .unwrap_or(false);
            if !active {
                return None;
            }
        }
        Some((impl_.get(), owner_fiber))
    }

    /// 注册一个服务实现。返回的 disposer 会**先等所有依赖者卸载完，再删自己的条目**
    /// （`reflect.ts:197-203`）。整件事是提供者 fiber 的一个 effect，提供者卸载即回收。
    pub fn provide(
        self: &Arc<Self>,
        ctx: &Ctx,
        name: &str,
        value: Dyn,
        check: Option<Check>,
    ) -> Result<Disposable> {
        let Some(fiber) = ctx.fiber_opt() else {
            return Err(format!("cannot provide service \"{name}\" on inactive context").into());
        };
        let store = Arc::clone(self);
        let ctx_in = ctx.clone();
        let name_owned: Box<str> = name.into();
        let fiber_for_setup = fiber.clone();
        // setup 是同步执行的，所以冲突结果立刻可见；失败时直接返回 `Err`，
        // **不产生恢复栈登记**（`effect_result` 的语义）——曾经这里先登记一条
        // 空壳、再在外层返回错误，调用方拿不到句柄，于是每次撞名都欠一笔永久条目。
        let disposable = fiber.effect_result(move |_| {
            let ctx = ctx_in;
            let realm = store.realm_of(&ctx, &name_owned);
            let impl_ = Arc::new(Impl::new(
                name_owned.clone(),
                value,
                Arc::downgrade(&fiber_for_setup),
                check,
                realm,
            ));
            {
                let mut impls = store.impls.lock().unwrap();
                if let Some(prev) = impls.get(&realm) {
                    // 冲突信息带上提供者的 fiber uid：这样才能区分
                    // "同一个 fiber 重复 provide"（= 卸载没清干净）与
                    // "两个 fiber 抢同一个名字"（= 真正的配置冲突）。
                    let provider = prev
                        .fiber
                        .upgrade()
                        .map(|fiber| format!("<{}#{}>", fiber.name(), fiber.uid()))
                        .unwrap_or_else(|| "<已卸载的提供者>".to_string());
                    return Err(format!("service \"{name_owned}\" 已被 {provider} 注册").into());
                }
                impls.insert(realm, impl_.clone());
            }
            // 提供者自己的依赖表也要有它，否则它自己读不到自己的服务。
            fiber_for_setup.set_dep(name_owned.clone(), impl_.clone());
            // 提交视图同样要登记——这是 `reflect.ts:193` 那一行：
            // `this.ctx.fiber.store![name] = impl`。
            fiber_for_setup.committed_insert(name_owned.clone(), impl_.clone());
            let store2 = Arc::clone(&store);
            // 对根上下文（及其派生上下文）使用 `HookCtx` 弱引用持有根 `Context`，
            // 防止 `app.root.provide(...)` 在 `root_fiber.disposables` 中构成 `root_keepalive` 强引用环。
            let hook_ctx2 = event::HookCtx::from_ctx(&ctx);
            let name2 = name_owned.clone();
            Ok(Disposable::new(move || {
                Box::pin(async move {
                    // 顺序与 `reflect.ts:197-203` 逐行一致：
                    //   ① 先摘全局表条目 → ② 通知依赖者 → ③ 等它们拆完 → ④ 才摘自己的提交视图。
                    // 先放锁再析构取出的 `Arc<Impl>`，避免用户值 `Drop` 重入 `Store` 导致自锁或锁中毒。
                    let removed = { store2.impls.lock().unwrap().remove(&realm) };
                    drop(removed);
                    let Some(ctx2) = hook_ctx2.upgrade() else {
                        return;
                    };
                    let dependents = store2.notify(&[&name2], &ctx2, true);
                    let provider_fiber = ctx2.fiber_opt();
                    let provider_tearing_down = provider_fiber.as_ref().is_none_or(|p| {
                        p.is_disposed() || p.state() == crate::fiber::FiberState::Unloading
                    });
                    // 若提供者正在卸载/处置且 `wait_for_dependents` 已耗尽 `drain_timeout_ms` 预算
                    // 并将剩余消费者移交后台，此处不再对仍在 `Loading`/`Active`/`Pending` 的
                    // 同一批消费者进行第二次无界等待。
                    let skip_all_after_drain_timeout = provider_tearing_down
                        && provider_fiber
                            .as_ref()
                            .is_some_and(|p| p.unload_drain_timed_out());
                    if !skip_all_after_drain_timeout {
                        let mut to_wait: Vec<Arc<Fiber>> = Vec::new();
                        let mut seen: std::collections::HashSet<u64> =
                            std::collections::HashSet::new();
                        for fiber in dependents {
                            if provider_fiber
                                .as_ref()
                                .is_some_and(|provider| Arc::ptr_eq(provider, &fiber))
                            {
                                continue;
                            }
                            if fiber.is_cycle_blocked(&name2) {
                                continue;
                            }
                            if let Some(provider) = &provider_fiber {
                                if let Some(cycle) = provider.detect_teardown_wait_cycle(&fiber) {
                                    match cycle {
                                        crate::fiber::TeardownWaitCycle::Ancestor(ancestor) => {
                                            provider.warn_ancestor_consumer(&ancestor);
                                        }
                                        crate::fiber::TeardownWaitCycle::CrossSubtree(blocking) => {
                                            provider.warn_teardown_cycle(&blocking);
                                        }
                                    }
                                    continue;
                                }
                            }
                            if provider_tearing_down
                                && (fiber.is_disposed()
                                    || fiber.state() == crate::fiber::FiberState::Unloading)
                            {
                                continue;
                            }
                            if seen.insert(fiber.fiber_id()) {
                                to_wait.push(fiber);
                            }
                        }
                        let drain_budget = store2
                            .lifecycle_policy()
                            .drain_timeout_ms
                            .map(std::time::Duration::from_millis);
                        let deadline = drain_budget
                            .filter(|_| tokio::runtime::Handle::try_current().is_ok())
                            .map(|limit| tokio::time::Instant::now() + limit);
                        match deadline {
                            None => {
                                for fiber in to_wait {
                                    if fiber.is_disposed() {
                                        fiber.wait_disposed().await;
                                    } else {
                                        fiber.settle().await;
                                    }
                                }
                            }
                            Some(deadline) => {
                                let mut iter = to_wait.into_iter();
                                while let Some(fiber) = iter.next() {
                                    let mut wait_fut: BoxFuture<()> = if fiber.is_disposed() {
                                        let target = fiber.clone();
                                        Box::pin(async move { target.wait_disposed().await })
                                    } else {
                                        fiber.settle()
                                    };
                                    if tokio::time::timeout_at(deadline, &mut wait_fut)
                                        .await
                                        .is_err()
                                    {
                                        let rest: Vec<Arc<Fiber>> = iter.collect();
                                        let budget_ms =
                                            drain_budget.map(|d| d.as_millis()).unwrap_or(0);
                                        let reason = format!(
                                            "等待依赖者 <{}#{}> 卸载超时（预算 {budget_ms} ms，仍有 {} 个依赖者在后台清理）",
                                            fiber.name(),
                                            fiber.fiber_id(),
                                            rest.len() + 1
                                        );
                                        if let Some(provider) = &provider_fiber {
                                            provider.record_cleanup_error(
                                                crate::fiber::CleanupErrorKind::Timeout,
                                                reason.clone(),
                                            );
                                            store2.log(Level::Error, &provider.name(), &reason);
                                        } else {
                                            store2.log(Level::Error, &name2, &reason);
                                        }
                                        if let Ok(handle) = tokio::runtime::Handle::try_current() {
                                            let guard = provider_fiber
                                                .as_ref()
                                                .map(|p| p.defer_background_cleanup());
                                            handle.spawn(async move {
                                                let _guard = guard;
                                                wait_fut.await;
                                                for other in rest {
                                                    if other.is_disposed() {
                                                        other.wait_disposed().await;
                                                    } else {
                                                        other.settle().await;
                                                    }
                                                }
                                            });
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    // 最后才从**自己的提交视图**里摘掉自己那条（`reflect.ts:202`）。
                    // 顺序是要害：放到这里，提供者的 disposer 在整个拆除过程中都还能
                    // 读到自己提供的服务——JS 那一行的注释就是
                    // *"ensure self access before dependencies cleanup"*。
                    if let Some(provider) = provider_fiber {
                        provider.remove_dep(&name2);
                        provider.committed_remove(&name2, realm);
                    }
                })
            }))
        })?;
        // 放到 `effect_result` 成功注册 disposer 之后再 `notify`：即使依赖者的 `Check` 谓词
        // 在 `notify` 内 panic，已插入的 `store.impls` 条目也已挂入恢复栈，不会永久泄漏。
        if fiber.state() == crate::fiber::FiberState::Active {
            self.notify(&[name], ctx, true);
        }
        Ok(disposable)
    }

    /// 覆盖已注册服务的值。只有提供者 fiber 自己可以写（`reflect.ts:164-175`）。
    ///
    /// M3-3：**写之前**先咨询同步写钩子链（`internal/set` 的 Rust 形态）——
    /// 任一钩子返回 `Some(result)` 即接管这次写入（`Some(Err(..))` 就是否决）。
    pub fn set(&self, ctx: &Ctx, name: &str, value: Dyn) -> Result<()> {
        let set_hooks: Vec<SetHook> = self
            .set_hooks
            .lock()
            .unwrap()
            .iter()
            .map(|(_, h)| h.clone())
            .collect();
        for hook in set_hooks {
            if let Some(result) = hook(ctx, name, &value) {
                return result;
            }
        }
        let Some(caller_fiber) = ctx.fiber_opt() else {
            return Err(format!("cannot set property \"{name}\" on inactive context").into());
        };
        if caller_fiber.is_disposed() {
            return Err(format!("cannot set property \"{name}\" on disposed fiber").into());
        }
        let realm = self.realm_of(ctx, name);
        let impl_ = {
            let impls = self.impls.lock().unwrap();
            impls
                .get(&realm)
                .cloned()
                .ok_or_else(|| format!("cannot set property \"{name}\" without provide"))?
        };
        let same_owner = impl_
            .fiber
            .upgrade()
            .is_some_and(|owner| Arc::ptr_eq(&owner, &caller_fiber));
        if !same_owner {
            return Err(format!("cannot set property \"{name}\" in multiple fibers").into());
        }
        // 先放锁再 drop 旧值：避免用户值的 `Drop` 重入 `Store`（死锁）或 panic（中毒锁）。
        let old = {
            let mut slot = impl_.value.lock().unwrap();
            std::mem::replace(&mut *slot, value)
        };
        drop(old);
        Ok(())
    }

    /// 依赖失效传播：这是整个框架**唯一**的"依赖图"实现，比想象中短得多。
    /// 没有拓扑排序——只有"重算 epoch"。
    ///
    /// M3-4：`broadcast_events` 为 true 时**同时**逐个服务名广播 `internal/service`
    /// （值取"当下"的实现，刚被移除 ⇒ `None`）。只有 provide 与移除两条路径广播
    /// （上游 `reflect.ts:223-227` 亦然）；fiber 状态迁移引发的重算**不广播**
    /// ——否则每次激活/卸载都会多出一串事件，且卸载开始那一刻的值是陈旧的。
    pub fn notify(
        self: &Arc<Self>,
        names: &[&str],
        provider_ctx: &Ctx,
        broadcast_events: bool,
    ) -> Vec<Arc<Fiber>> {
        self.notify_inner(names, provider_ctx, None, broadcast_events)
    }

    /// 与 [`Store::notify`] 相同，但用**注册时记录的 realm** 做过滤。
    ///
    /// 加载期在派生 `isolate` ctx 上 `provide` 时，provider 仍是 Loading，不会立刻通知；
    /// 激活时用 base ctx 重算 realm 会漏掉同域 consumer。这里由 `Impl.realm` 给出真值。
    pub fn notify_realm(
        self: &Arc<Self>,
        names: &[&str],
        provider_ctx: &Ctx,
        realm: RealmId,
        broadcast_events: bool,
    ) -> Vec<Arc<Fiber>> {
        self.notify_inner(names, provider_ctx, Some(realm), broadcast_events)
    }

    fn notify_inner(
        self: &Arc<Self>,
        names: &[&str],
        provider_ctx: &Ctx,
        realm_override: Option<RealmId>,
        broadcast_events: bool,
    ) -> Vec<Arc<Fiber>> {
        let mut touched: Vec<Arc<Fiber>> = Vec::new();
        let runtimes: Vec<Arc<Runtime>> = self.runtimes.lock().unwrap().clone();
        for runtime in runtimes {
            let fibers: Vec<Arc<Fiber>> = runtime.fibers.lock().unwrap().clone();
            for fiber in fibers {
                let mut hit = false;
                for name in names {
                    if !fiber.declares_inject(name) {
                        continue;
                    }
                    if let Some(fctx) = fiber.ctx_opt() {
                        let provider_realm =
                            realm_override.unwrap_or_else(|| self.realm_of(provider_ctx, name));
                        if self.realm_of(&fctx, name) != provider_realm {
                            continue;
                        }
                    }
                    hit = true;
                    fiber.check_impl(name);
                }
                if !hit {
                    continue;
                }
                fiber.refresh_desired();
                touched.push(fiber);
            }
        }
        // 浮空驱动：对应 JS 里 `_setEpoch` 里那个不被 await 的 promise。
        if tokio::runtime::Handle::try_current().is_ok() {
            for fiber in &touched {
                let fiber = fiber.clone();
                tokio::spawn(async move { fiber.settle().await });
            }
            // M3-4：逐个名字广播 `internal/service`。
            // - 值取**当下**的实现：provide 路径拿得到值；移除路径 impls 已经摘掉 ⇒ `None`
            //   （对齐上游 `this._getImpl(name, false)?.value` 的 undefined）。
            // - 带 `realm_filter`：只有与提供者同域的注册者收得到（P2-4 的消费点）。
            // - spawn 而不是 await：`notify` 在 provide/disposer 的同步路径上被调用。
            if broadcast_events {
                for name in names {
                    let store = Arc::clone(self);
                    let ctx = provider_ctx.clone();
                    let name = (*name).to_string();
                    let (value, filter) = match realm_override {
                        Some(target_realm) => {
                            let value = self.lookup(target_realm).map(|impl_| impl_.get());
                            let store_f = Arc::clone(self);
                            let name_f: Box<str> = name.as_str().into();
                            let filter: Filter = Arc::new(move |hook_ctx: &Ctx| {
                                store_f.realm_of(hook_ctx, &name_f) == target_realm
                            });
                            (value, Some(filter))
                        }
                        None => (
                            self.try_get(provider_ctx, &name, false),
                            self.realm_filter(provider_ctx, &name),
                        ),
                    };
                    tokio::spawn(async move {
                        let args: Args = vec![Dyn::new(name), Dyn::new(value)];
                        store
                            .dispatch(
                                Mode::Emit,
                                "internal/service",
                                &ctx,
                                args,
                                None,
                                filter.as_ref(),
                            )
                            .await;
                    });
                }
            }
        }
        touched
    }

    /// 本 fiber 提供出去的所有服务名（用于"提供者状态变化 → 通知依赖者"）。
    pub fn impls_owned_by(&self, fiber: &Arc<Fiber>) -> Vec<Box<str>> {
        self.impls
            .lock()
            .unwrap()
            .values()
            .filter(|impl_| {
                impl_
                    .fiber
                    .upgrade()
                    .map(|f| Arc::ptr_eq(&f, fiber))
                    .unwrap_or(false)
            })
            .map(|impl_| impl_.name.clone())
            .collect()
    }

    /// 与 [`Store::impls_owned_by`] 相同，但带上注册时的隔离域。
    ///
    /// 激活通知必须按这对 `(name, realm)` 发：同一个 fiber 可能在派生 isolate
    /// ctx 上提供多个域里的同名服务。
    pub fn impls_owned_by_with_realm(&self, fiber: &Arc<Fiber>) -> Vec<(Box<str>, RealmId)> {
        self.impls
            .lock()
            .unwrap()
            .values()
            .filter(|impl_| {
                impl_
                    .fiber
                    .upgrade()
                    .map(|f| Arc::ptr_eq(&f, fiber))
                    .unwrap_or(false)
            })
            .map(|impl_| (impl_.name.clone(), impl_.realm))
            .collect()
    }

    /// 当前所有已注册 fiber 的快照（供卸载等待图的环路检测遍历）。
    pub(crate) fn all_registered_fibers(&self) -> Vec<Arc<Fiber>> {
        let runtimes: Vec<Arc<Runtime>> = self.runtimes.lock().unwrap().clone();
        let mut out = Vec::new();
        for runtime in runtimes {
            let fibers: Vec<Arc<Fiber>> = runtime.fibers.lock().unwrap().clone();
            out.extend(fibers);
        }
        out
    }

    /// 直接依赖 `provider` 的所有消费者 fiber（用于检测直接/传递祖先消费者及跨子树等待环）。
    ///
    /// 同时检查 `deps`、`committed` 以及 `(store.impls ∪ provider.committed)` 对应的同域 `inject` 声明，
    /// 确保在 `provide` disposer 摘除 `store.impls` 之后仍能看到完整的卸载等待边。
    pub(crate) fn direct_dependents_of(&self, provider: &Arc<Fiber>) -> Vec<Arc<Fiber>> {
        let mut owned = self.impls_owned_by_with_realm(provider);
        for item in provider.committed_owned_with_realm() {
            if !owned.contains(&item) {
                owned.push(item);
            }
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for fiber in self.all_registered_fibers() {
            if Arc::ptr_eq(&fiber, provider) {
                continue;
            }
            let mut depends = fiber.has_recorded_dep_on(provider);
            if !depends && !owned.is_empty() {
                let fctx = fiber.ctx_opt();
                for (name, realm) in &owned {
                    if !fiber.declares_inject(name) || fiber.is_cycle_blocked(name) {
                        continue;
                    }
                    if fctx
                        .as_ref()
                        .is_none_or(|ctx| self.realm_of(ctx, name) == *realm)
                    {
                        depends = true;
                        break;
                    }
                }
            }
            if depends && seen.insert(fiber.fiber_id()) {
                out.push(fiber);
            }
        }
        out
    }

    /// 本 fiber 注册的**可调用服务**（`provide_iface` / 带 JSON 面的值）。
    ///
    /// 与 [`Store::impls_owned_by`] 同一口径：只按 fiber 身份过滤，不把注册键
    /// 当作第二套枚举语义。没有可调用面孔的值（纯数据 `Dyn`）不列出。方法名
    /// 排序去重，契约比对得到的是稳定集合。
    ///
    /// fiber 已销毁（`UID_DISPOSED`）时返回空：注册条目随生命周期消失，这里
    /// 不再去哈希表里按弱引用碰运气。调用方可用 `fiber.uid() == UID_DISPOSED`
    /// 区分“没有服务”和“实例已经没了”。
    pub fn services_of(&self, fiber: &Arc<Fiber>) -> Vec<ServiceInfo> {
        if fiber.uid() == crate::fiber::UID_DISPOSED {
            return Vec::new();
        }
        // 先在锁内只取适配器，再在锁外调 `methods()`：提供者的方法表实现
        // 不属于内核，不能在持有 `impls` 锁时执行。
        let registered: Vec<(String, Arc<dyn crate::ExternService>)> = {
            let impls = self.impls.lock().unwrap();
            impls
                .values()
                .filter(|impl_| {
                    impl_
                        .fiber
                        .upgrade()
                        .map(|own| Arc::ptr_eq(&own, fiber))
                        .unwrap_or(false)
                })
                .filter_map(|impl_| {
                    impl_
                        .get()
                        .adapter()
                        .map(|adapter| (impl_.name.to_string(), adapter))
                })
                .collect()
        };
        let mut services: Vec<ServiceInfo> = registered
            .into_iter()
            .map(|(name, iface)| {
                let mut methods = iface.methods();
                methods.sort();
                methods.dedup();
                ServiceInfo {
                    name,
                    version: iface.version(),
                    methods,
                }
            })
            .collect();
        services.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then(a.version.cmp(&b.version))
                .then(a.methods.cmp(&b.methods))
        });
        services.dedup();
        services
    }

    // ------------------------------------------------------------- provision（M5）

    /// 单个 fiber 的 provision 账（Def 48 / Def 76）。
    ///
    /// **规则 1 的落点**（见 [`ProvisionReport`] 的文档）：`declared` 为空 =
    /// **不透明** ⇒ 直接返回一条没有任何问题的记录，一条检查都不做。
    pub fn check_provision(&self, plugin: &Arc<dyn Plugin>, fiber: &Arc<Fiber>) -> ProvisionReport {
        let declared = plugin.provision();
        let mut installed: Vec<String> = self
            .impls_owned_by(fiber)
            .iter()
            .map(|name| name.to_string())
            .collect();
        installed.sort();
        let mut issues = Vec::new();
        if !declared.is_empty() {
            // Def 48：装了**声明之外**的 key（越界安装）。
            for key in &installed {
                if !declared.iter().any(|allowed| allowed == key) {
                    issues.push(format!(
                        "key \"{key}\" 装上了但**不在声明里**（Def 48）：声明 = {declared:?}"
                    ));
                }
            }
            // Def 76：激活**结束**了却还没装上声明里的 key。
            // 只查已经 ACTIVE 的 fiber——没跑过 apply 的（PENDING）"还没装"不是问题。
            if fiber.state() == crate::FiberState::Active {
                for key in &declared {
                    if !installed.iter().any(|name| name == key) {
                        issues.push(format!(
                            "key \"{key}\" **声明了但激活结束时没有安装**（Def 76）"
                        ));
                    }
                }
            }
        }
        ProvisionReport {
            plugin: plugin.name().to_string(),
            uid: fiber.uid(),
            declared,
            installed,
            issues,
        }
    }

    /// 全部存活 fiber 的 provision 账（诊断面；顺序 = 装载表顺序）。
    ///
    /// 只报告、不裁决：装了越界的 key 照旧可用（附 `issues`），
    /// 因为"能不能装"是策略问题，内核只把**事实**摊开（论文 §6.5 的能力口吻）。
    pub fn provision_report(&self) -> Vec<ProvisionReport> {
        let mut out = Vec::new();
        for runtime in self.runtimes.lock().unwrap().clone() {
            for fiber in runtime.fibers.lock().unwrap().clone() {
                out.push(self.check_provision(&runtime.plugin, &fiber));
            }
        }
        out
    }

    // ------------------------------------------------------------------ 事件

    pub fn on(
        self: &Arc<Self>,
        ctx: &Ctx,
        name: &str,
        handler: Handler,
        prepend: bool,
        global: bool,
    ) -> Disposable {
        // M3-1：先咨询**同步监听器钩子链**（`internal/listener` 的 Rust 形态）。
        // 钩子返回 `Some` ⇒ 这次注册被接管（对应上游 `events.ts:166-167` 的 bail 短路），
        // core 不再把 handler 放进事件表。
        let listener_hooks: Vec<ListenerHook> = self
            .listener_hooks
            .lock()
            .unwrap()
            .iter()
            .map(|(_, hook)| hook.clone())
            .collect();
        for hook in listener_hooks {
            if let Some(taken) = hook(ctx, name, &handler, prepend, global) {
                return taken;
            }
        }
        let store = Arc::clone(self);
        let ctx2 = ctx.clone();
        let name_owned: Box<str> = name.into();
        ctx.fiber().effect(move |_| {
            let sn = store.hook_sn.fetch_add(1, Ordering::SeqCst);
            let hook = Arc::new(event::owned(&ctx2, handler, global, sn));
            {
                let mut hooks = store.hooks.lock().unwrap();
                let list = hooks.entry(name_owned.clone()).or_default();
                if prepend {
                    list.insert(0, hook);
                } else {
                    list.push(hook);
                }
            }
            let store2 = store.clone();
            let name2 = name_owned.clone();
            crate::Disposable::sync(move || {
                let removed = {
                    let mut hooks = store2.hooks.lock().unwrap();
                    let mut removed = Vec::new();
                    if let Some(list) = hooks.get_mut(&name2) {
                        let mut i = 0;
                        while i < list.len() {
                            if list[i].sn == sn {
                                removed.push(list.remove(i));
                            } else {
                                i += 1;
                            }
                        }
                        if list.is_empty() {
                            hooks.remove(&name2);
                        }
                    }
                    removed
                };
                drop(removed);
            })
        })
    }

    pub fn hook_count(&self, name: &str) -> usize {
        self.hooks
            .lock()
            .unwrap()
            .get(name)
            .map(|l| l.len())
            .unwrap_or(0)
    }

    /// 应用关闭时清空事件表：`Hook` 持注册者 ctx，而 ctx 持 `Store`。
    /// 不清空的话，根级 hook 会让 `Store → Hook → ctx → Store` 留在堆上。
    pub(crate) fn clear_hooks(&self) {
        let old = std::mem::take(&mut *self.hooks.lock().unwrap());
        drop(old);
    }

    /// 注册一个**同步监听器钩子**：`ctx.on` 每次注册前都会先咨询它。
    ///
    /// 钩子返回 `Some(disposable)` ⇒ **接管**这次注册：core 不把 handler 放进事件表，
    /// 生命周期完全由返回的 `Disposable` 负责；返回 `None` ⇒ 交给下一个钩子 / 自动注册。
    ///
    /// 注册本身由调用者 fiber 拥有（effect）：插件卸载时钩子自动摘除。
    pub fn hook_listener<F>(self: &Arc<Self>, ctx: &Ctx, hook: F) -> crate::Disposable
    where
        F: Fn(&Ctx, &str, &Handler, bool, bool) -> Option<Disposable> + Send + Sync + 'static,
    {
        let store = self.clone();
        let hook: ListenerHook = Arc::new(hook);
        ctx.fiber().effect(move |_| {
            let sn = store.observer_sn.fetch_add(1, Ordering::SeqCst);
            store.listener_hooks.lock().unwrap().push((sn, hook));
            let store2 = store.clone();
            crate::Disposable::sync(move || {
                let removed = remove_by_sn(&store2.listener_hooks, sn);
                drop(removed);
            })
        })
    }

    /// 注册一个**同步读钩子**（M3-3）：`Ctx::require` 查表之前先咨询它。
    ///
    /// 返回 `Some(值)` ⇒ 接管这次读取；`None` ⇒ 落回正常解析。
    /// 钩子由注册它的 fiber 拥有（卸载即摘除）。
    pub fn hook_get<F>(self: &Arc<Self>, ctx: &Ctx, hook: F) -> crate::Disposable
    where
        F: Fn(&Ctx, &str) -> Option<Dyn> + Send + Sync + 'static,
    {
        let store = self.clone();
        let hook: GetHook = Arc::new(hook);
        ctx.fiber().effect(move |_| {
            let sn = store.observer_sn.fetch_add(1, Ordering::SeqCst);
            store.get_hooks.lock().unwrap().push((sn, hook));
            let store2 = store.clone();
            crate::Disposable::sync(move || {
                let removed = remove_by_sn(&store2.get_hooks, sn);
                drop(removed);
            })
        })
    }

    /// 注册一个**同步写钩子**（M3-3）：`Ctx::set` 落内核之前先咨询它。
    ///
    /// 返回 `Some(Ok(()))` ⇒ 接管且报成功；`Some(Err(..))` ⇒ 否决；
    /// `None` ⇒ 交给下一个钩子 / 内核的 `set`。钩子由注册它的 fiber 拥有。
    pub fn hook_set<F>(self: &Arc<Self>, ctx: &Ctx, hook: F) -> crate::Disposable
    where
        F: Fn(&Ctx, &str, &Dyn) -> Option<Result<()>> + Send + Sync + 'static,
    {
        let store = self.clone();
        let hook: SetHook = Arc::new(hook);
        ctx.fiber().effect(move |_| {
            let sn = store.observer_sn.fetch_add(1, Ordering::SeqCst);
            store.set_hooks.lock().unwrap().push((sn, hook));
            let store2 = store.clone();
            crate::Disposable::sync(move || {
                let removed = remove_by_sn(&store2.set_hooks, sn);
                drop(removed);
            })
        })
    }

    /// 取一次派发要跑的 handler 列表：**既有两轴**（realm/fiber 的 `filter`）
    /// 与 **M4 的 scope 轴**都在这一个点上裁决。
    ///
    /// `from` 是**派发点**的 ctx：scope 轴由它自己的谓词说了算（规则见
    /// [`crate::hook_scope`]）——没有 scope 时这一轴不参与，既有行为逐字不变。
    fn handlers(&self, name: &str, filter: Option<&Filter>, from: &Ctx) -> Vec<Handler> {
        let dispatch_scope = from.scope();
        // 先拍快照，**释放表锁**后再调用 filter/scope 谓词。谓词是用户代码，
        // 它可能再次查询 hook_count（或注册/摘除 hook）；持锁调用会自死锁。
        let snapshot = {
            let hooks = self.hooks.lock().unwrap();
            hooks.get(name).cloned().unwrap_or_default()
        };
        let mut handlers = Vec::with_capacity(snapshot.len());
        for hook in &snapshot {
            // 普通 hook 的 ctx 是强引用；内置 hook 是弱引用。升级失败说明根已关闭，
            // 这条内置 hook 不该再参与。
            let Some(hook_ctx) = hook.ctx.upgrade() else {
                continue;
            };
            if let Some(filter) = filter {
                if !hook.global && !filter(&hook_ctx) {
                    continue;
                }
            }
            if crate::hook_scope::allows(
                dispatch_scope.as_ref(),
                hook.global,
                hook.scope.as_ref(),
                &hook_ctx,
            ) {
                handlers.push(hook.handler.clone());
            }
        }
        handlers
    }

    /// `name` 上**带作用域**的注册都落在哪些 scope 里（M4 的诊断面）。
    ///
    /// 升序去重：一条注册一个 scope，同一个 scope 上多条也只算一次。
    /// 无 scope 的注册**不出现**（它们不属于任何作用域，对谁都参与）。
    pub fn hook_scopes(&self, name: &str) -> Vec<u64> {
        let hooks = self.hooks.lock().unwrap();
        let mut uids: Vec<u64> = hooks
            .get(name)
            .map(|list| {
                list.iter()
                    .filter_map(|hook| hook.scope.as_ref().map(|s| s.uid()))
                    .collect()
            })
            .unwrap_or_default();
        uids.sort_unstable();
        uids.dedup();
        uids
    }

    pub fn dispatch(
        self: &Arc<Self>,
        mode: Mode,
        name: &str,
        ctx: &Ctx,
        args: Args,
        tail: Option<BoxFuture<Ret>>,
        filter: Option<&Filter>,
    ) -> BoxFuture<Ret> {
        // 旧入口：语义逐字不变（不可取消）。M2c 的令牌走 `dispatch_cancellable`。
        self.dispatch_cancellable(mode, name, ctx, args, tail, filter, None)
    }

    /// **带取消令牌**的派发（M2c，D3）：令牌随 `Call.cancel` 到每个 handler。
    ///
    /// 内核本身不因取消而中断链——它只负责把"事实"交给 handler；
    /// 把在飞的挂起续延结算掉是载体层的职责（宿主侧的取消桥）。
    /// 旧入口 `dispatch` 等价于 `cancel = None`，因此**既有测试零改动**。
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_cancellable(
        self: &Arc<Self>,
        mode: Mode,
        name: &str,
        ctx: &Ctx,
        args: Args,
        tail: Option<BoxFuture<Ret>>,
        filter: Option<&Filter>,
        cancel: Option<crate::CancelToken>,
    ) -> BoxFuture<Ret> {
        let handlers = self.handlers(name, filter, ctx);
        let store = self.clone();
        let ctx = ctx.clone();
        let name_owned = name.to_string();
        Box::pin(async move {
            // 对应 JS：非 internal/* 事件先广播一条 internal/dispatch 供观测/调试。
            if !name_owned.starts_with("internal/") && store.hook_count("internal/dispatch") > 0 {
                let label = name_owned.clone();
                let argc = args.len();
                store
                    .dispatch(
                        Mode::Emit,
                        "internal/dispatch",
                        &ctx,
                        vec![Dyn::new(mode.as_str()), Dyn::new(label), Dyn::new(argc)],
                        None,
                        None,
                    )
                    .await;
            }
            event::dispatch(mode, handlers, ctx, args, tail, cancel).await
        })
    }

    /// 按名字建立隔离域过滤谓词：服务方法被调用时，只有同域内的监听者会被触发。
    pub fn realm_filter(self: &Arc<Self>, provider: &Ctx, name: &str) -> Option<Filter> {
        let store = self.clone();
        let provider = provider.clone();
        let name: Box<str> = name.into();
        Some(Arc::new(move |hook_ctx: &Ctx| {
            store.realm_of(hook_ctx, &name) == store.realm_of(&provider, &name)
        }))
    }

    /// 按 **fiber 子树**过滤监听器：放行"注册者 fiber 就是 `fiber`，或是它的后代"。
    ///
    /// 这是 harness `createScope`（`session-controller/src/client/scope.ts:44-57`）的通用化：
    /// 那边按 session tag 放行（"untagged 全局放行，tagged 只认同代"），这里按
    /// "注册是不是发生在这棵生命周期子树里"放行。
    /// 与 [`Store::realm_filter`] 是两条正交的轴（服务域 vs 生命周期子树）。
    pub fn fiber_filter(self: &Arc<Self>, fiber: &Arc<Fiber>) -> Option<Filter> {
        let target = fiber.uid();
        Some(Arc::new(move |hook_ctx: &Ctx| {
            let mut cursor = hook_ctx.fiber_opt();
            while let Some(fiber) = cursor {
                if fiber.uid() == target {
                    return true;
                }
                cursor = fiber.parent_ctx().and_then(|ctx| ctx.fiber_opt());
            }
            false
        }))
    }

    // ---------------------------------------------------------------- 注册表

    /// 创建一个插件实例。返回的 fiber 已经**开始收敛**（等价 JS 里那个不被 await 的
    /// 浮空 promise），调用方可以 `settle()` 等它稳定。
    pub fn plugin(
        self: &Arc<Self>,
        parent: &Ctx,
        plugin: Arc<dyn Plugin>,
        config: Config,
        inject: Inject,
    ) -> Arc<Fiber> {
        self.plugin_with_optional(parent, plugin, config, inject, &[])
    }

    /// 与 [`Store::plugin`] 相同，但额外登记一组**可选**依赖。
    ///
    /// 可选依赖在 fiber 开始收敛**之前**写入，因此插件 apply 里的
    /// `ctx.require` 一定能看到它们；它们不参与激活判定。
    pub fn plugin_with_optional(
        self: &Arc<Self>,
        parent: &Ctx,
        plugin: Arc<dyn Plugin>,
        config: Config,
        inject: Inject,
        optional_inject: &[String],
    ) -> Arc<Fiber> {
        self.plugin_with_host_label(parent, plugin, config, inject, optional_inject, None)
    }

    /// 与 [`Store::plugin_with_optional`] 相同，但在 `Fiber` 创建瞬间绑定不可变宿主行标。
    ///
    /// 绑定发生在 `apply` 启动之前，因此插件在首次 `apply` 内部发起 `call_iface` 时即可
    /// 稳定读取到由宿主绑定的 `CallerIdentity::row_label`；该行标不会向下继承给子插件。
    pub fn plugin_with_host_label(
        self: &Arc<Self>,
        parent: &Ctx,
        plugin: Arc<dyn Plugin>,
        config: Config,
        inject: Inject,
        optional_inject: &[String],
        host_label: Option<&str>,
    ) -> Arc<Fiber> {
        let mut combined_optional = plugin.optional_inject();
        for name in optional_inject {
            if !combined_optional.iter().any(|existing| existing == name) {
                combined_optional.push(name.clone());
            }
        }
        let runtime = self.runtime_for(&plugin);
        let fiber = Fiber::new(
            parent,
            config,
            inject,
            combined_optional,
            Some(runtime),
            self,
            host_label.map(Arc::<str>::from),
        );
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let fiber = fiber.clone();
            handle.spawn(async move { fiber.settle().await });
        }
        fiber
    }

    fn runtime_for(self: &Arc<Self>, plugin: &Arc<dyn Plugin>) -> Arc<Runtime> {
        let key = plugin.key();
        let mut runtimes = self.runtimes.lock().unwrap();
        if let Some(existing) = runtimes
            .iter()
            .find(|r| !r.retired.load(Ordering::Acquire) && r.key == key)
        {
            return existing.clone();
        }
        let runtime = Arc::new(Runtime {
            key,
            name: plugin.name().to_string(),
            plugin: plugin.clone(),
            fibers: Mutex::new(Vec::new()),
            retired: AtomicBool::new(false),
        });
        runtimes.push(runtime.clone());
        runtime
    }

    pub fn runtime_count(&self) -> usize {
        self.runtimes.lock().unwrap().len()
    }

    /// 按插件**显示名**（不是身份键）取出所有存活的 fiber。
    /// 诊断与运维用：HMR、启动审计、以及"停用某一行的所有实例"。
    pub fn fibers_by_plugin_name(&self, name: &str) -> Vec<Arc<Fiber>> {
        self.runtimes
            .lock()
            .unwrap()
            .iter()
            .filter(|runtime| runtime.name == name)
            .flat_map(|runtime| runtime.fibers.lock().unwrap().clone())
            .collect()
    }

    /// 挂上**根 fiber** 的弱引用（由 [`crate::Fiber::root`] 调用；强引用在 `App` 上）。
    pub(crate) fn bind_root_fiber(&self, fiber: &Arc<Fiber>) {
        *self.root_fiber.lock().unwrap() = Some(Arc::downgrade(fiber));
    }

    /// 根 fiber（诊断用；`App` 还活着时必定可升级）。
    pub fn root_fiber(&self) -> Option<Arc<Fiber>> {
        self.root_fiber
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
    }

    /// 所有存活的 runtime 快照：`(显示名, fiber 数, 身份键)`。
    pub fn inventory(&self) -> Vec<(String, usize, String)> {
        self.runtimes
            .lock()
            .unwrap()
            .iter()
            .map(|runtime| {
                (
                    runtime.name.clone(),
                    runtime.fibers.lock().unwrap().len(),
                    runtime.key.to_string(),
                )
            })
            .collect()
    }

    /// 一次性返回某插件当前的所有实例供调用方依次 `dispose()`（HMR / 卸载插件用）。
    ///
    /// 注意：只要仍有活跃 fiber，不提前把 `Runtime` 移出 `self.runtimes`，确保期间上游提供者
    /// 卸载等待与环检测仍能观察到这些实例；每个实例在 `dispose()` 完成后由 `DisposeDone` 统一摘除。
    pub fn delete_plugin(&self, key: &str) -> Vec<Arc<Fiber>> {
        let mut removed_runtimes = Vec::new();
        let mut fibers = Vec::new();
        {
            let mut runtimes = self.runtimes.lock().unwrap();
            let mut i = 0;
            while i < runtimes.len() {
                if !runtimes[i].retired.load(Ordering::Acquire) && &*runtimes[i].key == key {
                    runtimes[i].retired.store(true, Ordering::Release);
                    let live = runtimes[i].fibers.lock().unwrap().clone();
                    if live.is_empty() {
                        removed_runtimes.push(runtimes.remove(i));
                        continue;
                    }
                    fibers.extend(live);
                }
                i += 1;
            }
        }
        // 锁外释放 `Arc<Runtime>`，防止用户 `Plugin::drop` 重入 `Store` 时在 `self.runtimes` 上死锁。
        drop(removed_runtimes);
        fibers
    }

    pub(crate) fn register_fiber(&self, runtime: &Arc<Runtime>, fiber: &Arc<Fiber>) -> bool {
        // 统一锁序：`self.runtimes` → `runtime.fibers`，且拒绝向已退役 runtime 复活新 fiber。
        let mut runtimes = self.runtimes.lock().unwrap();
        if runtime.retired.load(Ordering::Acquire) {
            return false;
        }
        if !runtimes.iter().any(|r| Arc::ptr_eq(r, runtime)) {
            runtimes.push(runtime.clone());
        }
        runtime.fibers.lock().unwrap().push(fiber.clone());
        true
    }

    pub(crate) fn unregister_fiber(&self, runtime: &Arc<Runtime>, fiber: &Arc<Fiber>) {
        // 与 `register_fiber` / `inventory` 相同锁序：`self.runtimes` → `runtime.fibers`。
        let mut runtimes = self.runtimes.lock().unwrap();
        let is_empty = {
            let mut fibers = runtime.fibers.lock().unwrap();
            fibers.retain(|f| !Arc::ptr_eq(f, fiber));
            fibers.is_empty()
        };
        if is_empty {
            runtimes.retain(|r| !Arc::ptr_eq(r, runtime));
        }
    }

    /// 配置解析：先过 `internal/config` 瀑布（loader 在这里做 `!!js` 插值），
    /// 最后交给插件自己的**同步**校验器（cordis 明确拒绝异步 schema）。
    ///
    /// M3-2：派发实参 `[fiber, raw]`——首实参是**正在解析的这个 fiber**
    /// （上游 `fiber.ts:230` 的 `waterfall('internal/config', this, …)`），
    /// 于是监听者能做 per-fiber 的插值/改写。
    ///
    /// M4-4：**瀑布被中断（没有监听者给出配置值）= 错误**。原来这里会静默回落 `raw`，
    /// 而 `!!js` 的插值监听者正是"算不出来就中断"的那一个——静默回落的后果是
    /// **原始标记流进插件的配置**（看起来像"配了个对象"），那是最难查的一类静默错误。
    pub fn resolve_config(
        self: &Arc<Self>,
        ctx: &Ctx,
        runtime: &Arc<Runtime>,
        raw: Config,
    ) -> BoxFuture<Result<Config>> {
        let Some(fiber) = ctx.fiber_opt() else {
            return Box::pin(async { Err("cannot resolve config on inactive context".into()) });
        };
        if fiber.is_disposed() {
            return Box::pin(async { Err("cannot resolve config on disposed fiber".into()) });
        }
        let plugin = runtime.plugin.clone();
        let handlers = self.handlers("internal/config", None, ctx);
        let ctx = ctx.clone();
        Box::pin(async move {
            let tail_raw = raw.clone();
            let tail: BoxFuture<Ret> = Box::pin(async move { Some(Dyn::new(tail_raw)) });
            let result = event::dispatch(
                Mode::Waterfall,
                handlers,
                ctx,
                vec![Dyn::shared(fiber), Dyn::new(raw.clone())],
                Some(tail),
                None,
            )
            .await;
            let final_raw = match result {
                Some(value) => match value.downcast::<Config>() {
                    Some(config) => (*config).clone(),
                    None => {
                        return Err(
                            "internal/config 的监听者返回了非配置值（应当原样透传或替换配置）"
                                .to_string()
                                .into(),
                        )
                    }
                },
                None => {
                    return Err(
                        "internal/config 解析被监听者中断（没有任何监听者给出配置值）——\
                                最常见的原因是某个 `!!js` 监听者求值失败，它的错误日志里带具体路径"
                            .to_string()
                            .into(),
                    )
                }
            };
            plugin.validate(final_raw).map_err(|err| err.into())
        })
    }
}

#[derive(Debug, Clone)]
pub enum ResolveError {
    /// 声明了必需依赖但提供者未就绪。
    Inactive(String),
    /// 没声明 `inject` 就访问该服务。
    NoInject(String),
    /// 跨越了隔离域边界。
    OutOfRealm(String),
    /// 服务在，但它的**值形态**不是被请求的那个类型（M6）。
    ///
    /// 这条变体是 G6 的下半截：过去类型不匹配被伪装成 [`ResolveError::NoInject`]，
    /// 于是"没声明 inject"（配置问题）与"类型对不上"（契约问题）在日志里长得一模一样。
    /// `expected` 是 `std::any::type_name` 的结果（`Iface<dyn Greeter>` 这类），
    /// 只在诊断里用，不参与任何判断。
    TypeMismatch {
        /// 读的那个键。
        name: String,
        /// 期望的类型。
        expected: &'static str,
    },
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::Inactive(name) => {
                write!(
                    f,
                    "cannot get required service \"{name}\" in inactive context"
                )
            }
            ResolveError::NoInject(name) => {
                write!(f, "cannot get property \"{name}\" without inject")
            }
            ResolveError::OutOfRealm(name) => {
                write!(f, "cannot get property \"{name}\" across isolate boundary")
            }
            ResolveError::TypeMismatch { name, expected } => {
                write!(
                    f,
                    "cannot use property \"{name}\" as {expected}: value has another type"
                )
            }
        }
    }
}

impl std::error::Error for ResolveError {}

fn remove_by_sn<T>(list: &Mutex<Vec<(u64, T)>>, sn: u64) -> Vec<(u64, T)> {
    let mut guard = list.lock().unwrap();
    let mut removed = Vec::new();
    let mut i = 0;
    while i < guard.len() {
        if guard[i].0 == sn {
            removed.push(guard.remove(i));
        } else {
            i += 1;
        }
    }
    removed
}
