//! Context：服务的容器。
//!
//! # 为什么不复刻 JS 的 Proxy
//! JS 里 `ctx.foo` 靠 Proxy 拦截 + `createTraceable` 影子对象自动做两件事：
//! ① 读属性 → 解析服务；② 服务方法体内的 `this.ctx` 自动重绑到**调用点**上下文，
//! 使 `ctx.tools.register(...)` 的注册归属调用者的 fiber。
//!
//! 这两件事在 Rust 里分别是：
//! ① `ctx.require_as::<T>("foo")`——显式，且用 `Result` 把"没声明 inject 就读服务"
//!    变成可处理的错误，不再是运行期 panic；
//! ② 服务方法首参传 `&Ctx`（use-site）——注册天然归属调用者。
//!
//! 于是 `ReflectService` 的 283 行 Proxy 逻辑、`createTraceable` 的影子机制、
//! `mixin` / `accessor` / `createCallable` 全部消失：**这是"短小精悍"的最大红利**。
//!
//! 本文件零 `unsafe`：所有需要顺父链向上走的方法都收 `self: &Ctx`（即 `&Arc<Context>`），
//! 而不是靠指针回转把 `&Context` 变回 `Arc<Context>`。

use crate::dyn_value::{BoxFuture, Config, Disposable, Dyn, Result};
use crate::event::{Args, Filter, Mode, Ret};
use crate::fiber::{Fiber, FiberState};
use crate::scope::Scope;
use crate::store::{Inject, Level, RealmId, ResolveError, Store};
use crate::Plugin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub type Ctx = Arc<Context>;

/// 把一层配置并入累积结果（M3 的合并规则，`resolve_intercept` / `resolve_caller_meta` 共用）。
fn merge_layer(acc: &mut Option<Config>, layer: Config) {
    if layer.is_null() {
        return;
    }
    if let Config::Object(head) = &layer {
        if let Some(Config::Object(base)) = acc {
            for (key, value) in head {
                base.insert(key.clone(), value.clone());
            }
            return;
        }
    }
    *acc = Some(layer);
}

/// 宿主/内核绑定的调用方身份（来自调用点 `Context` 所属的 `Fiber`，不依赖 `TraceSink` 或线程局部观测态）。
///
/// - 派生 `isolate` / `intercept` / `filter` 上下文继承所属 `Fiber` 的同一身份；
/// - 由装载器挂载的行 fiber 携带不可变 `row_label`；
/// - 插件自行创建的子 fiber 拥有独立的 `fiber_uid` / `plugin`，**不会**继承父行的 `row_label`；
/// - 已处置上下文（fiber 弱引用失效或已 `UID_DISPOSED`）的 `is_root` 恒为 `false`（fail-closed）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerIdentity {
    /// 调用点 fiber 的唯一标识（`UID_ROOT` 表示宿主根上下文，`UID_DISPOSED` 表示已处置）。
    pub fiber_uid: u64,
    /// 绑定到该 fiber 的插件名（根上下文为 `"root"`）。
    pub plugin: String,
    /// 若该 fiber 由装载器挂载，则为宿主绑定的不可变配置行标（否则为 `None`）。
    pub row_label: Option<String>,
    /// 是否为存活的宿主根上下文。
    pub is_root: bool,
}

impl std::fmt::Display for CallerIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(label) = &self.row_label {
            write!(f, "row={label} ({}#{})", self.plugin, self.fiber_uid)
        } else {
            write!(f, "{}#{}", self.plugin, self.fiber_uid)
        }
    }
}

/// 宿主管理的 `call_iface` / `call_iface_stream` 调用被方法白名单策略拒绝。
///
/// 拒绝发生在服务解析、接口检查与提供者执行之前，因此提供者代码必然未执行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodUnauthorized {
    pub caller: CallerIdentity,
    pub service: String,
    pub method: String,
    pub reason: String,
}

impl std::fmt::Display for MethodUnauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "调用被宿主方法白名单拒绝（caller={}, target={}.{}）: {}",
            self.caller, self.service, self.method, self.reason
        )
    }
}

impl std::error::Error for MethodUnauthorized {}

/// 单次 `call_iface_with` / `call_iface_stream_with` 调用的可选控制面参数。
///
/// 字段保持私有，后续追加 deadline / trace baggage 不破坏既有调用方。
#[derive(Clone, Debug, Default)]
pub struct CallOptions {
    cancel: Option<crate::CancelToken>,
}

impl CallOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// 绑定调用方显式取消令牌：
    /// - 调前已取消 ⇒ 不执行提供者（ADR 0003 `host_cancel` + `not_executed`）；
    /// - 调中取消 ⇒ 唤醒 T1 提供者的 [`CallContext::cancel`]，并向 T2 动态库投递 `OP_CANCEL`。
    pub fn with_cancel(mut self, cancel: crate::CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn cancel(&self) -> Option<&crate::CancelToken> {
        self.cancel.as_ref()
    }
}

/// 惰性、无锁热路径的调用取消聚合槽位。
///
/// 只有在提供者（或载体）实际调用 [`CallContext::cancel`] / [`CallContext::caller_cancel`] 时
/// 才物化聚合 [`crate::CancelToken`] 并挂接父令牌；从不检查取消的热路径零分配、零锁竞争。
///
/// `cancel_on_drop()` 与 `caller_token()` / `full_token()` 之间采用经典 Dekker `SeqCst`
/// 栅栏配对，保证跨线程并发 drop 与惰性初始化在 x86/ARM 弱内存序下均绝不丢取消。
pub(crate) struct CallCancelSlot {
    dropped: AtomicBool,
    explicit: Option<crate::CancelToken>,
    callee_gen: Option<crate::CancelToken>,
    caller_token: std::sync::OnceLock<crate::CancelToken>,
    full_token: std::sync::OnceLock<crate::CancelToken>,
}

impl CallCancelSlot {
    pub(crate) fn new(
        explicit: Option<crate::CancelToken>,
        callee_gen: Option<crate::CancelToken>,
    ) -> Self {
        Self {
            dropped: AtomicBool::new(false),
            explicit,
            callee_gen,
            caller_token: std::sync::OnceLock::new(),
            full_token: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn has_caller_cancel_source(&self) -> bool {
        self.explicit.is_some()
    }

    pub(crate) fn cancel_on_drop(&self) {
        self.dropped.store(true, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        if let Some(token) = self.caller_token.get() {
            token.cancel();
        }
        if let Some(token) = self.full_token.get() {
            token.cancel();
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        if self.dropped.load(Ordering::SeqCst) {
            return true;
        }
        if let Some(token) = self.full_token.get() {
            if token.is_cancelled() {
                return true;
            }
        }
        if let Some(token) = self.caller_token.get() {
            if token.is_cancelled() {
                return true;
            }
        }
        self.explicit
            .as_ref()
            .is_some_and(crate::CancelToken::is_cancelled)
            || self
                .callee_gen
                .as_ref()
                .is_some_and(crate::CancelToken::is_cancelled)
    }

    pub(crate) fn caller_token(&self) -> &crate::CancelToken {
        let token = self.caller_token.get_or_init(|| {
            if self.dropped.load(Ordering::SeqCst) {
                return crate::CancelToken::already_cancelled();
            }
            let combined = match &self.explicit {
                None => crate::CancelToken::new(),
                Some(explicit) => explicit.child(),
            };
            if self.dropped.load(Ordering::SeqCst) {
                combined.cancel();
            }
            combined
        });
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.dropped.load(Ordering::SeqCst) {
            token.cancel();
        }
        token
    }

    pub(crate) fn full_token(&self) -> &crate::CancelToken {
        let token = self.full_token.get_or_init(|| {
            if self.dropped.load(Ordering::SeqCst) {
                return crate::CancelToken::already_cancelled();
            }
            let parents = [self.explicit.as_ref(), self.callee_gen.as_ref()];
            let mut active = parents.into_iter().flatten();
            let combined = match active.next() {
                None => crate::CancelToken::new(),
                Some(first) => crate::CancelToken::link_all(std::iter::once(first).chain(active)),
            };
            if self.dropped.load(Ordering::SeqCst) {
                combined.cancel();
            }
            combined
        });
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.dropped.load(Ordering::SeqCst) {
            token.cancel();
        }
        token
    }
}

/// 单次服务调用的正交控制面上下文（随 [`crate::ExternService::call`] / `call_stream` 传入）。
///
/// 字段保持私有，后续扩展 deadline / baggage / trace span 对所有实现零破坏。
#[derive(Clone)]
pub struct CallContext {
    caller_meta: Option<Config>,
    caller: CallerIdentity,
    correlation_id: Option<Arc<str>>,
    call_id: u64,
    parent_call_id: u64,
    cancel_slot: Arc<CallCancelSlot>,
    variant_sha256: Arc<std::sync::OnceLock<Arc<str>>>,
}

impl CallContext {
    /// 构造脱离上下文树的独立调用控制面（用于单测或直接调用 [`crate::ExternService`]）。
    pub fn detached(caller_meta: Option<Config>) -> Self {
        Self {
            caller_meta,
            caller: CallerIdentity {
                fiber_uid: crate::fiber::UID_ROOT,
                plugin: "root".to_string(),
                row_label: None,
                is_root: true,
            },
            correlation_id: None,
            call_id: 0,
            parent_call_id: 0,
            cancel_slot: Arc::new(CallCancelSlot::new(None, None)),
            variant_sha256: Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// 为独立构造的 [`CallContext`] 绑定显式取消令牌。
    pub fn with_cancel(mut self, cancel: crate::CancelToken) -> Self {
        self.cancel_slot = Arc::new(CallCancelSlot::new(Some(cancel), None));
        self
    }

    /// 调用点上的合并元数据 `d(k) ⊕ ι(k)`（M3，右偏）；无元数据时为 `None`。
    pub fn caller_meta(&self) -> Option<&Config> {
        self.caller_meta.as_ref()
    }

    /// 消费上下文并零拷贝取出 `caller_meta`。
    pub fn into_caller_meta(self) -> Option<Config> {
        self.caller_meta
    }

    /// 宿主绑定的调用方身份（不依赖 `TraceSink` 或线程局部观测态）。
    pub fn caller(&self) -> &CallerIdentity {
        &self.caller
    }

    /// 当前调用的关联标识（ADR 0009 §2.2）。
    pub fn correlation_id(&self) -> Option<&str> {
        self.correlation_id.as_deref()
    }

    /// 当前调用的 Span ID（未开启追踪且未安装拦截器时为 0，ADR 0014 平面一）。
    pub fn call_id(&self) -> u64 {
        self.call_id
    }

    /// 发起本次调用时的父 Span ID（根调用为 0，ADR 0014 平面一）。
    pub fn parent_call_id(&self) -> u64 {
        self.parent_call_id
    }

    /// 当前调用的关联标识引用计数句柄（零拷贝跨任务传递）。
    pub fn correlation_id_arc(&self) -> Option<Arc<str>> {
        self.correlation_id.clone()
    }

    /// 完整协作取消令牌（惰性物化）：任一取消源（显式 [`CallOptions::with_cancel`]、
    /// 提供方活跃代次卸载、调用 Future/Stream 被丢弃）触发时均会立即置位并唤醒。
    ///
    /// 调用方卸载通过托管任务（`spawn_scoped`）或 T2 派发树清理释放 Future / 触发显式令牌传播，
    /// 不在调用方尚未进入 teardown 闭环前抢跑；若发起调用时提供方已处于 `Unloading` 阶段
    /// （优雅退出期清理调用），也不会误挂接已取消的代次令牌。
    pub fn cancel(&self) -> &crate::CancelToken {
        self.cancel_slot.full_token()
    }

    /// 仅包含调用方侧取消源（显式令牌 ∪ Future/Stream 丢弃，不含提供方卸载）的取消令牌。
    ///
    /// 供跨边界载体（如 T2 `PluginIface`）区分「调用方主动取消（`host_cancel`）」与
    /// 「提供方实例卸载排水（`host_lifecycle`）」。
    pub fn caller_cancel(&self) -> &crate::CancelToken {
        self.cancel_slot.caller_token()
    }

    /// 是否绑定了调用方显式取消令牌（不含纯 Drop-to-Cancel）。
    pub fn has_caller_cancel_source(&self) -> bool {
        self.cancel_slot.has_caller_cancel_source()
    }

    /// 零分配快速判断是否已取消（不触发聚合令牌物化）。
    pub fn is_cancelled(&self) -> bool {
        self.cancel_slot.is_cancelled()
    }

    /// 记录本次调用实际执行者的变体内容哈希（如 T3 worker 二进制的 SHA-256）。
    ///
    /// 仅首次写入生效；宿主会在 `TraceRecord::variant_sha256` 中优先采用本次调用的归因，
    /// 避免重启/热更竞态下误归因到其他代次的实现。
    pub fn record_variant_sha256(&self, sha: impl Into<Arc<str>>) {
        let _ = self.variant_sha256.set(sha.into());
    }

    /// 读取本次调用已记录的变体内容哈希（未记录时为 `None`）。
    pub fn variant_sha256(&self) -> Option<Arc<str>> {
        self.variant_sha256.get().cloned()
    }
}

impl std::fmt::Debug for CallContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallContext")
            .field("caller", &self.caller)
            .field("correlation_id", &self.correlation_id)
            .field("has_caller_meta", &self.caller_meta.is_some())
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// 给 `call_iface` Future 包装 Drop-to-Cancel 守卫：
/// 正常 `Ready` 完成时置位 `completed = true`；未完成即被丢弃时在释放内层 Future **之前**
/// 同步触发 `slot.cancel_on_drop()`，确保 T1 后台子任务与内层 `Drop` 钩子都能立刻观察到取消。
struct CancellableCallFuture {
    slot: Arc<CallCancelSlot>,
    completed: bool,
    inner: BoxFuture<Result<Config>>,
}

impl std::future::Future for CancellableCallFuture {
    type Output = Result<Config>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match self.inner.as_mut().poll(cx) {
            std::task::Poll::Ready(out) => {
                self.completed = true;
                std::task::Poll::Ready(out)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl Drop for CancellableCallFuture {
    fn drop(&mut self) {
        if !self.completed {
            self.slot.cancel_on_drop();
        }
    }
}

fn pre_dispatch_cancel_error(service: &str, method: &str) -> crate::Error {
    Box::new(
        crate::ErrorPayload::new(format!("调用 {service}.{method} 在执行前已取消"))
            .with_code("host_cancel")
            .with_category("cancel")
            .with_certainty("not_executed"),
    )
}

/// 引擎便利通道（M3 通道 ②，**明确不是** Def 26 的 d(k)）。
///
/// 「本插件实际拿到的配置」+「每个已声明依赖在调用点上的合并结果」，一次给全。
///
/// 与论文的分工：[`ExternService::call`](crate::ExternService::call) 的 `caller_meta`
/// 是**提供者侧**在被调用时读到的那一个实参（论文的形态）；这里是**消费侧自省面**，
/// 供诊断、审计与"插件想知道自己声明的服务配置最终长什么样"这类需要。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedConfig {
    /// 本插件（fiber）**已解析**的配置（`internal/config` 与插件校验器之后）。
    pub plugin: Config,
    /// 已声明的依赖名 → 调用点合并结果（`声明 ⊕ intercept 链`，右偏）。
    ///
    /// 只有**声明过**的名字会出现（`inject` 列表）；没声明过的服务名不会凭空出现，
    /// 哪怕链上恰好有同名层。
    pub services: std::collections::BTreeMap<String, Config>,
}

pub struct Context {
    pub store: Arc<Store>,
    pub parent: Option<Ctx>,
    /// 反向绑定：ctx → fiber。**只持 `Weak`**（M4）——派生 ctx（作用域/隔离域/intercept）
    /// 会把它带下去，强引用会让"派生一个 ctx"变成"给 fiber 加一次计数"，
    /// 而作用域按定义要比 fiber 活得久（见 [`crate::ScopeAnchor`]）。
    /// 根 fiber 的强引用由 [`crate::App`] 持有；插件 fiber 的由装载表/父 fiber 的 effect 持有。
    fiber: Mutex<Option<Weak<Fiber>>>,
    /// 隔离域表：`name -> 域 id`，沿父链冒泡。
    pub isolate: Arc<Scope<Box<str>, RealmId>>,
    /// intercept 配置链，沿父链冒泡、子遮蔽父。
    pub intercept: Arc<Scope<Box<str>, Config>>,
    /// **组件声明链**（论文的 `d`，M3）：`inject: { <svc>: <config> }` 里那些
    /// 非 null 的声明，挂在**声明者自己**的 ctx 上并沿父链冒泡。
    ///
    /// 与 `intercept`（论文的 `ι`）分开两条链是 M3 的全部要害：
    /// 提供者侧读到的合并结果**右偏**——context 携带的 `ι` 覆盖组件声明的 `d`
    /// （论文 p.897-902），所以声明必须能被排到最低优先级，
    /// 而"最近 intercept 层 > 祖先层"这一半只讲 `ι` 自己的链。
    /// 声明与 `ι` 一起冒泡，是"子插件调用时也带着父的声明"这条既有语义。
    declare: Arc<Scope<Box<str>, Config>>,
    /// **作用域**（M4）：`Ctx::filter` 派生的注册期作用域；派生 ctx 继承它。
    ///
    /// 与 `isolate`（服务域）/`intercept`（元数据）都不同：它是"注册**在哪里**"的
    /// 身份，派发期由调用点自己的谓词裁决（见 [`crate::hook_scope`]）。
    hook_scope: Option<Arc<crate::ScopeAnchor>>,
    /// 关联标识（ADR 0009 §2.2）：多会话并发下绑定到会话上下文的 `session_id` / `run_id`，
    /// 由所有派生 ctx 继承并在 `call_iface` 发起时进入调用作用域。
    correlation_id: Option<Arc<str>>,
    pub base_url: Option<String>,
    /// **仅供根 ctx**：强持根 fiber，保证 `App::new().root` 这种只留下 root 的用法
    /// 仍保有 fiber 身份。根 fiber 对 ctx 只持弱引用（`ctx_weak`），所以这里不构成环；
    /// 它 drop 时顺带清空事件表，打断 `Store → Hook → ctx → Store`。
    root_keepalive: Mutex<Option<RootKeepalive>>,
}

/// 根 ctx 的保活字段：根 fiber 的强引用 + 关闭时清 hook。
struct RootKeepalive {
    _fiber: Arc<Fiber>,
    store: Arc<Store>,
}

impl Drop for RootKeepalive {
    fn drop(&mut self) {
        self._fiber.cancel_on_drop();
        self.store.clear_hooks();
    }
}

struct PreparedIfaceCall {
    started: std::time::Instant,
    traced: bool,
    has_interceptors: bool,
    correlation_id: Option<Arc<str>>,
    caller_uid: u64,
    callee_uid: u64,
    callee_plugin: String,
    call_id: u64,
    parent_call_id: u64,
    iface: Arc<dyn crate::ExternService>,
    cancel_slot: Arc<CallCancelSlot>,
    call_variant_slot: Arc<std::sync::OnceLock<Arc<str>>>,
    call_ctx: CallContext,
    invocation: Option<crate::CallInvocation>,
}

impl Context {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn assemble(
        store: Arc<Store>,
        parent: Option<Ctx>,
        isolate: Arc<Scope<Box<str>, RealmId>>,
        intercept: Arc<Scope<Box<str>, Config>>,
        declare: Arc<Scope<Box<str>, Config>>,
        hook_scope: Option<Arc<crate::ScopeAnchor>>,
        correlation_id: Option<Arc<str>>,
        fiber: Option<Weak<Fiber>>,
        base_url: Option<String>,
    ) -> Ctx {
        Arc::new(Context {
            store,
            parent,
            fiber: Mutex::new(fiber),
            isolate,
            intercept,
            declare,
            hook_scope,
            correlation_id,
            base_url,
            root_keepalive: Mutex::new(None),
        })
    }

    pub(crate) fn new_root(store: Arc<Store>) -> Ctx {
        Self::assemble(
            store,
            None,
            Scope::root(),
            Scope::root(),
            Scope::root(),
            None,
            None,
            None,
            None,
        )
    }

    /// 声明链的当前快照（`Fiber::new` 往父链上追加自己的 `inject` 时用）。
    pub(crate) fn declarations(&self) -> Arc<Scope<Box<str>, Config>> {
        self.declare.clone()
    }

    pub(crate) fn attach_fiber(&self, fiber: &Arc<Fiber>) {
        *self.fiber.lock().unwrap() = Some(Arc::downgrade(fiber));
    }

    /// 给**根 ctx** 装上根 fiber 的保活强引用（由 [`crate::Fiber::root`] 调用）。
    pub(crate) fn attach_root_fiber(&self, fiber: &Arc<Fiber>) {
        *self.root_keepalive.lock().unwrap() = Some(RootKeepalive {
            _fiber: fiber.clone(),
            store: self.store.clone(),
        });
    }

    /// 为根纤维上的派生上下文构造“脱父”副本与指向根上下文的弱引用，
    /// 供 `HookCtx::DerivedRoot` 保留派生作用域而不强持 `root_keepalive`。
    pub(crate) fn detach_root_for_hook(self: &Ctx) -> (Ctx, Weak<Context>) {
        let mut cursor = self.clone();
        while let Some(parent) = cursor.parent.clone() {
            cursor = parent;
        }
        let fiber = self.fiber.lock().unwrap().clone();
        let detached = Self::assemble(
            self.store.clone(),
            None,
            self.isolate.clone(),
            self.intercept.clone(),
            self.declare.clone(),
            self.hook_scope.clone(),
            self.correlation_id.clone(),
            fiber,
            self.base_url.clone(),
        );
        (detached, Arc::downgrade(&cursor))
    }

    pub fn fiber(&self) -> Arc<Fiber> {
        self.fiber_opt()
            .expect("context has no fiber（没有绑定过，或它的 fiber 已经走了）")
    }

    pub fn fiber_opt(&self) -> Option<Arc<Fiber>> {
        self.fiber.lock().unwrap().as_ref().and_then(Weak::upgrade)
    }

    /// 该上下文是否曾经绑定过 fiber（即使 fiber 已被处置释放也返回 `true`）。
    pub(crate) fn has_attached_fiber(&self) -> bool {
        self.fiber.lock().unwrap().is_some()
    }

    /// 弱引用版本。后台任务（如热重载监听）应该持有 `Weak` 而不是 `Arc`，
    /// 否则它们会在插件卸载后继续把整棵上下文树吊住——
    /// 这与内核里"dispose 时清空 `Fiber.ctx` 以打破引用环"的意图直接冲突。
    pub fn downgrade(self: &Ctx) -> std::sync::Weak<Context> {
        Arc::downgrade(self)
    }

    /// **本 ctx 自己**绑的 fiber 的弱引用（不冒泡）。派生 ctx 把它带下去：
    /// 只有父 ctx 自己绑过 fiber 时才传（`Fiber::new` 的挂载 ctx 因此照旧
    /// "无 fiber"，M1 的语义不被牵连），而且传的是 `Weak`——
    /// 派生 ctx 不增加 fiber 的强引用计数（M4 的"作用域比 fiber 活得久"）。
    pub(crate) fn fiber_weak(&self) -> Option<Weak<Fiber>> {
        self.fiber.lock().unwrap().clone()
    }

    // ---------------------------------------------------------------- 作用域（M4）

    /// 派生一个**作用域子 context**（M4，论文之外的"上游对齐项"，G4）：
    /// - 它在父 ctx 之上叠一个**新的作用域身份**（[`crate::ScopeAnchor`]），
    ///   谓词 `predicate` 在派发期逐个裁决"某个注册参不参与"（入参是**注册者**的 ctx，
    ///   对齐上游 `events.ts:76-85` 的 `filter.call(thisArg, hook.ctx)`）；
    /// - 它**带着调用者的 fiber**（G18）：在它上面注册事件是合法操作，
    ///   注册出来的东西照旧由那条 fiber 拥有、随它卸载；
    /// - 服务解析、隔离域、intercept 链、声明链都照常继承。
    ///
    /// 身份与父键关系见 [`crate::ScopeAnchor`]：作用域比 fiber 活得久。
    pub fn filter(self: &Ctx, predicate: crate::hook_scope::ScopePredicate) -> Ctx {
        let anchor = crate::ScopeAnchor::new(self.fiber_weak(), predicate);
        Self::assemble(
            self.store.clone(),
            Some(self.clone()),
            self.isolate.clone(),
            self.intercept.clone(),
            self.declare.clone(),
            Some(anchor),
            self.correlation_id.clone(),
            self.fiber_weak(),
            self.base_url.clone(),
        )
    }

    /// [`Context::filter`] 的常用组合：只放行**自己这一支**的注册
    /// （自己 + 经 [`Context::bind_scope_parent`] 挂在它下面的后代）。
    ///
    /// 多 agent / 多会话 / 子代理树的标准写法（M11 的 spike 就用它）：
    /// 每个 agent 一个作用域 ctx，各自的拦截器只对自己这一支可见。
    pub fn filter_subtree(self: &Ctx) -> Ctx {
        // 谓词需要锚点本身，而锚点又由 `filter` 造出来——用一个"先建、再回填"的槽。
        // 槽里放锚点的 **Weak**：谓词由锚点持有，若槽再强持锚点就会形成
        // `anchor -> predicate -> slot -> anchor` 的环，丢弃作用域 ctx 后锚点仍不释放。
        let slot: Arc<Mutex<Option<Weak<crate::ScopeAnchor>>>> = Arc::new(Mutex::new(None));
        let slot_in = slot.clone();
        let scoped = self.filter(Arc::new(move |hook_ctx: &Ctx| {
            let Some(anchor) = slot_in.lock().unwrap().as_ref().and_then(Weak::upgrade) else {
                return false;
            };
            hook_ctx
                .scope()
                .map(|hook_anchor| anchor.is_ancestor_or_self_of(&hook_anchor))
                .unwrap_or(false)
        }));
        *slot.lock().unwrap() = scoped.scope().map(|anchor| Arc::downgrade(&anchor));
        scoped
    }

    /// 本 ctx 的作用域（没有就是 `None`；派生 ctx 继承父的）。
    pub fn scope(&self) -> Option<Arc<crate::ScopeAnchor>> {
        self.hook_scope.clone()
    }

    /// 本 ctx 是不是在 `other` 的作用域**家族**里（自己、或沿父键链能到达它）。
    ///
    /// 作用域之间**默认互不可见**（这对多 agent 隔离是要害），
    /// 于是"我这一支"要显式绑定：见 [`Context::bind_scope_parent`] 与
    /// [`Context::filter_subtree`]。
    pub fn in_scope_of(self: &Ctx, other: &Ctx) -> bool {
        match (self.scope(), other.scope()) {
            (Some(mine), Some(theirs)) => theirs.is_ancestor_or_self_of(&mine),
            _ => false,
        }
    }

    /// 把本 ctx 的作用域挂到 `parent` 的下面（**可重绑**）：之后
    /// `self.in_scope_of(parent)` 成立，子代理树的关系也就成了链。
    ///
    /// 成环（父是自己的后代，或就是自己）会被**拒**，且关系原封不动——
    /// 作用域链是要参与可见性裁决的，环会让它变成"人人可见我"。
    pub fn bind_scope_parent(self: &Ctx, parent: &Ctx) -> std::result::Result<(), String> {
        let (Some(mine), Some(theirs)) = (self.scope(), parent.scope()) else {
            return Err(
                "绑定作用域父键要求两边都是作用域 ctx（用 `filter`/`filter_subtree` 派生）"
                    .to_string(),
            );
        };
        mine.bind_parent(&theirs)
    }

    /// 派生一个子上下文，等价 JS 的 `Object.create(this)`。
    ///
    /// `intercept`/`declare` 是**两张表各取一份快照**（M3）：调用方通常只改其中一张。
    /// 作用域与 fiber **原样继承**（M4 / G18）：子 context 上的注册因此照样归属
    /// 调用者的 fiber，`hook_scope` 也照样带下去。
    pub(crate) fn extend_with(
        self: &Ctx,
        intercept: Arc<Scope<Box<str>, Config>>,
        declare: Arc<Scope<Box<str>, Config>>,
    ) -> Ctx {
        Self::assemble(
            self.store.clone(),
            Some(self.clone()),
            self.isolate.clone(),
            intercept,
            declare,
            self.hook_scope.clone(),
            self.correlation_id.clone(),
            self.fiber_weak(),
            self.base_url.clone(),
        )
    }

    /// 派生一个子上下文（两张表都原样继承）。
    pub fn extend(self: &Ctx) -> Ctx {
        self.extend_with(self.intercept.clone(), self.declare.clone())
    }

    /// 派生一个绑定关联标识的子上下文（ADR 0009 §2.2）。
    ///
    /// 用于单机多会话并发：每个会话派生一份带 `session_id` / `run_id` 的 ctx，
    /// 其后代 ctx（`extend`/`filter`/`isolate`/`intercept`）自动继承该标识，
    /// 所有经它发起的 `call_iface` 及其下游 T2→T2 调用链（含 `STATUS_PENDING` 续延）
    /// 都会把同一 `correlation_id` 写入 `TraceRecord`。
    pub fn with_correlation(self: &Ctx, id: impl Into<Arc<str>>) -> Ctx {
        Self::assemble(
            self.store.clone(),
            Some(self.clone()),
            self.isolate.clone(),
            self.intercept.clone(),
            self.declare.clone(),
            self.hook_scope.clone(),
            Some(id.into()),
            self.fiber_weak(),
            self.base_url.clone(),
        )
    }

    /// 读取本上下文绑定的关联标识；未绑定时为 `None`。
    pub fn correlation_id(&self) -> Option<&str> {
        self.correlation_id.as_deref()
    }

    /// 读取本上下文绑定的共享关联标识（O(1) 引用计数克隆，避免热路径重复堆分配）。
    pub fn correlation_id_arc(&self) -> Option<Arc<str>> {
        self.correlation_id.clone()
    }

    /// 隔离域：`name` 从此走独立的服务域。传入相同 `label` 即共享同一域
    /// （等价 JS 的 `isolate(name, label)`）。
    pub fn isolate(self: &Ctx, name: &str, label: Option<RealmId>) -> Ctx {
        let realm = label.unwrap_or_else(|| self.store.alloc_realm());
        let isolate = Scope::child(&self.isolate, name.into(), realm);
        Self::assemble(
            self.store.clone(),
            Some(self.clone()),
            isolate,
            self.intercept.clone(),
            self.declare.clone(),
            self.hook_scope.clone(),
            self.correlation_id.clone(),
            self.fiber_weak(),
            self.base_url.clone(),
        )
    }

    /// 为下层插件叠加一条 intercept 配置（论文的 `ι`）。
    pub fn intercept(self: &Ctx, name: &str, config: Config) -> Ctx {
        let intercept = Scope::child(&self.intercept, name.into(), config);
        self.extend_with(intercept, self.declare.clone())
    }

    /// 沿一条链收集某个名字的全部层，**祖先优先、后代覆盖**（M3 的合并规则）。
    ///
    /// 两层都是对象 ⇒ 浅合并（后者覆盖同键）；否则**后来者整个替换**——
    /// "右偏"在非对象层上同样成立（JS 的 `Object.assign` 也是如此）。
    /// `Config::Null` 表示"这一层没有配置"，直接跳过（与 `Fiber::new` 的跳过一致）。
    fn merge_chain(chain: &Arc<Scope<Box<str>, Config>>, name: &str) -> Option<Config> {
        let mut layers = Vec::new();
        let mut cursor = Some(chain.clone());
        while let Some(scope) = cursor {
            if let Some(found) = scope.own(name) {
                layers.push(found.clone());
            }
            cursor = scope.parent_arc();
        }
        let mut merged: Option<Config> = None;
        for layer in layers.into_iter().rev() {
            merge_layer(&mut merged, layer);
        }
        merged
    }

    /// 沿 intercept 链收集某个服务的全部配置，**祖先优先、后代覆盖**
    /// （对应 `service.ts:51-67` 的 `resolveConfig`）。
    pub fn resolve_intercept(&self, name: &str) -> Option<Config> {
        Self::merge_chain(&self.intercept, name)
    }

    /// 提供者侧读到的那个实参（M3 通道 ①）：`merge(组件声明 d, context 携带的 ι)`，**右偏**。
    ///
    /// 优先级（高 → 低）：最近 intercept 层 > 祖先 intercept 层 > 组件声明。
    /// 声明来自调用者 fiber 的 `inject: { <svc>: <config> }` 条目，`ctx.intercept` 链是 `ι`；
    /// 两者都没有 ⇒ `None`（**不**编造空对象：调用方据此决定要不要下发这个字段）。
    pub fn resolve_caller_meta(&self, name: &str) -> Option<Config> {
        let mut merged = Self::merge_chain(&self.declare, name);
        if let Some(intercept) = self.resolve_intercept(name) {
            merge_layer(&mut merged, intercept);
        }
        merged
    }

    // ---------------------------------------------------------------- 服务

    /// 读一个必需服务。未声明注入、未就绪、跨域都会给出与 cordis 一致的可读错误。
    pub fn require(self: &Ctx, name: &str) -> std::result::Result<Dyn, ResolveError> {
        self.store.resolve(self, name)
    }

    /// 读一个可选服务：不做注入检查，`None` 表示不可用。
    pub fn get(self: &Ctx, name: &str) -> Option<Dyn> {
        self.store.try_get(self, name, true)
    }

    /// 类型化读：`ctx.require_as::<Tools>("tools")?`
    ///
    /// M6：**类型不匹配**有独立变体 [`ResolveError::TypeMismatch`]（原来伪装成
    /// [`ResolveError::NoInject`]——"没声明"与"类型不对"两件事在日志里分不开）。
    pub fn require_as<T: Send + Sync + 'static>(
        self: &Ctx,
        name: &str,
    ) -> std::result::Result<Arc<T>, ResolveError> {
        let value = self.require(name)?;
        value
            .downcast::<T>()
            .ok_or_else(|| ResolveError::TypeMismatch {
                name: name.into(),
                expected: std::any::type_name::<T>(),
            })
    }

    /// 读一个 **T1 typed 服务**（M6，G6）：值形态是 [`crate::Iface<T>`]，
    /// 取回的是**同一份** `Arc<T>`（不加引用层）。
    ///
    /// `#[cordis::service]` 生成的访问器（`<Trait>Service::of`）落在它上面；
    /// 手写插件也可以直接用：`ctx.iface::<dyn Greeter>("greeter@1")?`。
    /// 键的命名规则是 `<name>@<major>`（§6.6 路线 1）。
    pub fn iface<T: ?Sized + Send + Sync + 'static>(
        self: &Ctx,
        name: &str,
    ) -> std::result::Result<Arc<T>, ResolveError> {
        let value = self.require(name)?;
        value
            .downcast::<crate::Iface<T>>()
            .map(|wrapped| wrapped.0.clone())
            .ok_or_else(|| ResolveError::TypeMismatch {
                name: name.into(),
                expected: std::any::type_name::<crate::Iface<T>>(),
            })
    }

    pub fn get_as<T: Send + Sync + 'static>(self: &Ctx, name: &str) -> Option<Arc<T>> {
        self.get(name).and_then(|value| value.downcast::<T>())
    }

    /// 读本 fiber 声明的 **volatile 引用**（M4-5；`path` 是点号路径，与
    /// [`Plugin::volatile_paths`](crate::Plugin::volatile_paths) 里的写法一致）。
    ///
    /// 引用在 fiber 的整个生命周期内**身份稳定**：只差 volatile 字段的配置更新
    /// 会改写它的快照，而不会重挂插件——插件因此可以放心缓存它（连接池、目录句柄……）。
    /// 卸载/重挂会换一个新的引用（`apply` 会再跑一次，插件重新取即可）。
    ///
    /// 没有声明过这个路径 ⇒ `None`（**不**猜、不给默认值：静默给个空引用会让
    /// "配置没生效"变成几小时后才发现的问题）。
    pub fn volatile(self: &Ctx, path: &str) -> Option<Arc<crate::VolatileRef>> {
        self.fiber_opt()?.volatile_ref(path)
    }

    /// 注册服务。返回的 disposer 会先等依赖者卸载完，再摘除自己的条目。
    pub fn provide(self: &Ctx, name: &str, value: Dyn) -> Result<Disposable> {
        self.store.provide(self, name, value, None)
    }

    /// 带就绪谓词的注册（对应 JS 的 `Service[check]`）。
    pub fn provide_checked(
        self: &Ctx,
        name: &str,
        value: Dyn,
        check: crate::store::Check,
    ) -> Result<Disposable> {
        self.store.provide(self, name, value, Some(check))
    }

    pub fn set(self: &Ctx, name: &str, value: Dyn) -> Result<()> {
        self.store.set(self, name, value)
    }

    /// 注册一个**带方法的服务**（跨 ABI 可调用的接口）。
    ///
    /// `version` 是接口版本：接口只能**追加方法**，所以请求方用 ≤ 的版本总能工作。
    pub fn provide_iface(
        self: &Ctx,
        name: &str,
        iface: Arc<dyn crate::ExternService>,
    ) -> Result<Disposable> {
        self.store
            .provide(self, name, Dyn::new(crate::IfaceRef(iface)), None)
    }

    /// 返回由内核/宿主绑定到本上下文的调用方身份。
    ///
    /// 直接从本上下文所属的 `Fiber` 读取，完全独立于 `TraceSink` 与线程局部
    /// `current_caller_uid()`；已处置上下文按 fail-closed 语义返回 `is_root = false`。
    pub fn caller_identity(&self) -> CallerIdentity {
        match self.fiber_opt() {
            Some(fiber) => {
                let fiber_uid = fiber.uid();
                CallerIdentity {
                    fiber_uid,
                    plugin: fiber.name().to_string(),
                    row_label: fiber.host_label().map(str::to_string),
                    is_root: fiber_uid == crate::fiber::UID_ROOT,
                }
            }
            None => CallerIdentity {
                fiber_uid: crate::fiber::UID_DISPOSED,
                plugin: "<disposed>".to_string(),
                row_label: None,
                is_root: false,
            },
        }
    }

    /// 调用一个带方法的服务。
    ///
    /// 逐层校验，且每层的失败原因都可区分（**可降级** vs **不可降级**）：
    /// 0. 若宿主安装了调用授权策略（[`Store::set_call_auth_hook`]），先校验宿主绑定的
    ///    [`CallerIdentity`] 与目标 `(service, method)` → 未授权返回 [`MethodUnauthorized`]；
    /// 1. 服务不存在 → `ResolveError`（能力缺失，可降级）；
    /// 2. 服务存在但**没有可调用面孔**（既不是接口，也没挂 JSON 面）→ 明确报错（配置/契约错误）；
    /// 3. 请求版本高于提供版本 → [`crate::IfaceVersionMismatch`]（契约错误）；
    /// 4. 方法不存在 → 明确报错并**列出可用方法**（可执行的诊断）。
    ///
    /// 「有没有可调用面孔」的唯一判据是 [`crate::Dyn::adapter`]（M6）——于是
    /// `ctx.provide_iface`（T2 提供者）与 `#[cordis::service]` 的 typed 服务
    /// 走的是**同一条**调用路径。
    pub fn call_iface(
        self: &Ctx,
        service: &str,
        version: u32,
        method: &str,
        args: Config,
    ) -> BoxFuture<Result<Config>> {
        self.call_iface_with(service, version, method, args, CallOptions::new())
    }

    /// 带控制面选项（如显式 [`crate::CancelToken`]）调用一个带方法的服务。
    ///
    /// 与 [`Context::call_iface`] 共用同一套授权、解析与版本/方法校验；额外提供：
    /// - 调前已取消短路：返回结构化 `ErrorPayload(code="host_cancel", category="cancel", certainty="not_executed")`，不执行提供者；
    /// - 协作取消传播：将显式令牌、调用方/提供方活跃代次令牌与 Future 丢弃统一注入 [`CallContext`]。
    pub fn call_iface_with(
        self: &Ctx,
        service: &str,
        version: u32,
        method: &str,
        args: Config,
        opts: CallOptions,
    ) -> BoxFuture<Result<Config>> {
        // 解析与元数据在**调用时**算；校验与真正的调用留在 future 里
        // （await 之前不产生副作用——既有语义，逐字保留）。
        //
        // 没有安装记录出口与拦截器时，调用器不分配 Span ID、也不包多余 poll 作用域：
        // ADR 0009 要求“未安装 sink 只多一次原子读”。
        let prepared = match self.prepare_iface_call(service, method, opts, false) {
            Ok(p) => p,
            Err(err) => return Box::pin(async move { Err(err) }),
        };
        let PreparedIfaceCall {
            started,
            traced,
            has_interceptors,
            correlation_id,
            caller_uid,
            callee_uid,
            callee_plugin,
            call_id,
            parent_call_id,
            iface,
            cancel_slot,
            call_variant_slot,
            call_ctx,
            invocation,
        } = prepared;
        let trace_native = iface.trace_native_calls();
        let store = self.store.clone();
        let (trace_service, trace_method) = (service.to_string(), method.to_string());
        let check_correlation = correlation_id.clone();
        let inner: BoxFuture<Result<Config>> = Box::pin(async move {
            if let Err(err) = Self::check_iface_call(&iface, &trace_service, version, &trace_method)
            {
                if traced {
                    let corr = check_correlation.or_else(crate::trace::current_correlation_id);
                    store.record_trace(crate::trace::failed(
                        format!("{trace_service}.{trace_method}"),
                        parent_call_id,
                        caller_uid,
                        corr,
                        &trace_service,
                        "iface_check_failed",
                        started,
                    ));
                }
                return Err(err);
            }
            // Future 创建后、首次 poll 前已被取消：同样按 not_executed 短路。
            if call_ctx.is_cancelled() {
                if traced {
                    let corr = check_correlation.or_else(crate::trace::current_correlation_id);
                    store.record_trace(crate::trace::failed(
                        format!("{trace_service}.{trace_method}"),
                        parent_call_id,
                        caller_uid,
                        corr,
                        &trace_service,
                        "host_cancel",
                        started,
                    ));
                }
                return Err(pre_dispatch_cancel_error(&trace_service, &trace_method));
            }
            let interceptors = if has_interceptors {
                Some(store.call_interceptors_snapshot())
            } else {
                None
            };
            let record_native = traced && iface.trace_native_calls();
            let entered_provider = if traced || has_interceptors {
                Some(Arc::new(std::sync::atomic::AtomicBool::new(false)))
            } else {
                None
            };
            let mut settlement = if traced || has_interceptors {
                Some(CallSettlementGuard {
                    store: store.clone(),
                    iface: Arc::clone(&iface),
                    call_variant_slot: Arc::clone(&call_variant_slot),
                    name: format!("{trace_service}.{trace_method}"),
                    call_id,
                    parent_call_id,
                    caller_uid,
                    callee_uid,
                    callee_plugin: callee_plugin.clone(),
                    correlation_id: check_correlation.clone(),
                    started,
                    traced,
                    record_native,
                    interceptors: interceptors.clone(),
                    invocation: invocation.clone(),
                    entered_provider: entered_provider.clone().unwrap(),
                    settled: false,
                })
            } else {
                None
            };
            let effective_args =
                if let (Some(chain), Some(inv)) = (interceptors.as_deref(), invocation.as_ref()) {
                    let cancel_tok = call_ctx.cancel();
                    match crate::interceptor::run_before_interceptors(chain, inv, args, cancel_tok)
                        .await
                    {
                        Ok(next) => next,
                        Err(payload) => {
                            let code = payload.code.as_str();
                            let code_str = if code.is_empty() { "iface_error" } else { code };
                            if let Some(g) = settlement.as_mut() {
                                g.settle(crate::trace::Outcome::Err(code_str.into()), true);
                            }
                            return Err(payload);
                        }
                    }
                } else {
                    args
                };

            if let Some(flag) = entered_provider.as_ref() {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }
            let result = iface
                .call(call_ctx, trace_method.clone(), effective_args)
                .await;
            let outcome = match &result {
                Ok(_) => crate::trace::Outcome::Ok,
                Err(err) => {
                    let code = crate::classify_error_code(err.as_ref(), "iface_error");
                    crate::trace::Outcome::Err(code.into_owned().into_boxed_str())
                }
            };
            if let Some(g) = settlement.as_mut() {
                g.settle(outcome, false);
            }
            result
        });
        let future: BoxFuture<Result<Config>> = Box::pin(CancellableCallFuture {
            slot: cancel_slot,
            completed: false,
            inner,
        });
        let span_id = if traced && trace_native { call_id } else { 0 };
        if traced || has_interceptors || correlation_id.is_some() || span_id != 0 {
            crate::trace::scope_caller_with_span(future, caller_uid, correlation_id, span_id)
        } else {
            future
        }
    }

    /// 按**流**调用一个带方法的服务（ADR 0001 §5）。
    ///
    /// 与 [`Context::call_iface`] 同一套解析与逐层校验（缺服务 / 没有可调用面孔 /
    /// 版本过高 / 未知方法收敛到同一条可读错误），区别只在结果形态：这里**立刻**
    /// 返回 [`crate::AsyncStream`]，块随后到达（提供者推、消费者逐块取）。
    ///
    /// 提供者不必写流式代码：默认实现把它的返回值当成"长度 1 的流"。
    pub fn call_iface_stream(
        self: &Ctx,
        service: &str,
        version: u32,
        method: &str,
        args: Config,
    ) -> Result<crate::AsyncStream> {
        self.call_iface_stream_with(service, version, method, args, CallOptions::new())
    }

    /// 带控制面选项（如显式 [`crate::CancelToken`]）按**流**调用一个带方法的服务。
    pub fn call_iface_stream_with(
        self: &Ctx,
        service: &str,
        version: u32,
        method: &str,
        args: Config,
        opts: CallOptions,
    ) -> Result<crate::AsyncStream> {
        let prepared = self.prepare_iface_call(service, method, opts, true)?;
        let PreparedIfaceCall {
            started,
            traced,
            has_interceptors,
            correlation_id,
            caller_uid,
            callee_uid,
            callee_plugin,
            call_id,
            parent_call_id,
            iface,
            cancel_slot,
            call_variant_slot,
            call_ctx,
            invocation,
        } = prepared;

        if let Err(err) = Self::check_iface_call(&iface, service, version, method) {
            if traced {
                self.store.record_trace(crate::trace::failed(
                    format!("{service}.{method}"),
                    parent_call_id,
                    caller_uid,
                    correlation_id,
                    service,
                    "iface_check_failed",
                    started,
                ));
            }
            return Err(err);
        }
        // 异步流服务先验宿主托管能力：在首次 poll 触发业务副作用之前校验调用方 fiber 与 Tokio 运行时，
        // 彻底避免“无法托管后台任务却已发出外部请求”。
        if iface.is_async_stream() {
            let lifecycle_err = if tokio::runtime::Handle::try_current().is_err() {
                Some(crate::StreamError::new(
                    crate::StreamErrorKind::LifecycleUnavailable,
                    "异步流式调用必须在 Tokio 运行时内发起",
                ))
            } else {
                match self.fiber_opt() {
                    Some(fiber) if fiber.can_spawn_native_task() => None,
                    _ => Some(crate::StreamError::new(
                        crate::StreamErrorKind::LifecycleUnavailable,
                        "当前上下文没有活跃可托管的 fiber：无法将异步流后台任务纳入生命周期",
                    )),
                }
            };
            if let Some(err) = lifecycle_err {
                if traced {
                    self.store.record_trace(crate::trace::failed(
                        format!("{service}.{method}"),
                        parent_call_id,
                        caller_uid,
                        correlation_id,
                        service,
                        err.code(),
                        started,
                    ));
                }
                return Err(Box::new(err));
            }
        }
        let interceptors = if has_interceptors {
            Some(self.store.call_interceptors_snapshot())
        } else {
            None
        };
        let record_native = traced && iface.trace_native_calls();
        let trace_name = format!("{service}.{method}");
        let entered_provider = if traced || has_interceptors {
            Some(Arc::new(std::sync::atomic::AtomicBool::new(false)))
        } else {
            None
        };
        let mut settlement = if traced || has_interceptors {
            Some(CallSettlementGuard {
                store: self.store.clone(),
                iface: Arc::clone(&iface),
                call_variant_slot: Arc::clone(&call_variant_slot),
                name: trace_name.clone(),
                call_id,
                parent_call_id,
                caller_uid,
                callee_uid,
                callee_plugin: callee_plugin.clone(),
                correlation_id: correlation_id.clone(),
                started,
                traced,
                record_native,
                interceptors: interceptors.clone(),
                invocation: invocation.clone(),
                entered_provider: entered_provider.clone().unwrap(),
                settled: false,
            })
        } else {
            None
        };
        let (sink, mut stream) = crate::StreamSink::new(iface.stream_window());
        let mut future: BoxFuture<Result<()>> = {
            let _caller_guard = crate::trace::enter_caller_uid(caller_uid);
            let _guard = correlation_id
                .as_ref()
                .map(|cid| crate::trace::enter_correlation(Some(cid.clone())));
            let _span_guard =
                (record_native && call_id != 0).then(|| crate::trace::enter_call_span(call_id));
            if let (Some(chain), Some(inv)) = (interceptors.clone(), invocation.clone()) {
                let iface_c = Arc::clone(&iface);
                let method_owned = method.to_string();
                let sink_c = sink.clone();
                let entered_flag = entered_provider.clone();
                Box::pin(async move {
                    let cancel_tok = call_ctx.cancel();
                    let effective_args = match crate::interceptor::run_before_interceptors(
                        &chain, &inv, args, cancel_tok,
                    )
                    .await
                    {
                        Ok(next) => next,
                        Err(payload) => return Err(payload as crate::Error),
                    };
                    if let Some(flag) = entered_flag.as_ref() {
                        flag.store(true, std::sync::atomic::Ordering::Release);
                    }
                    iface_c
                        .call_stream(call_ctx, method_owned, effective_args, sink_c)
                        .await
                })
            } else {
                if let Some(flag) = entered_provider.as_ref() {
                    flag.store(true, std::sync::atomic::Ordering::Release);
                }
                iface.call_stream(call_ctx, method.to_string(), args, sink.clone())
            }
        };
        let span_id = if record_native { call_id } else { 0 };
        if traced
            || has_interceptors
            || span_id != 0
            || correlation_id.is_some()
            || caller_uid != crate::fiber::UID_ROOT
            || crate::trace::current_caller_uid() != caller_uid
        {
            future = crate::trace::scope_caller_with_span(
                future,
                caller_uid,
                correlation_id.clone(),
                span_id,
            );
        }
        // 提供者的前半段要**现在就跑到第一个挂起点**：同步实现的提供者（含一切跨 ABI 的）
        // 在这一步就把窗口填满；真异步的提供者交给运行时继续跑——消费者于是可以立刻
        // 开始取块（生产与消费并行，而不是串行等待整条流算完）。
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        match future.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(Ok(())) => {
                let outcome = match sink.failed_code() {
                    Some(code) => crate::trace::Outcome::Err(code),
                    None => crate::trace::Outcome::Ok,
                };
                if let Some(g) = settlement.as_mut() {
                    g.entered_provider
                        .store(true, std::sync::atomic::Ordering::Release);
                    g.settle(outcome, false);
                }
                stream.attach_call_cancel(cancel_slot);
                Ok(stream)
            }
            // 同步失败：当场报错（流本身随 `stream` 的丢弃一起收场）。
            std::task::Poll::Ready(Err(err)) => {
                let code = crate::classify_error_code(err.as_ref(), "iface_error");
                let outcome = crate::trace::Outcome::Err(code.into_owned().into_boxed_str());
                if let Some(g) = settlement.as_mut() {
                    let intercepted = !g
                        .entered_provider
                        .load(std::sync::atomic::Ordering::Acquire);
                    g.settle(outcome, intercepted);
                }
                Err(err)
            }
            std::task::Poll::Pending => {
                let Some(fiber) = self.fiber_opt() else {
                    let err = crate::StreamError::new(
                        crate::StreamErrorKind::LifecycleUnavailable,
                        "提供者的流式实现还没就绪，而当前上下文没有绑定 fiber：\
                         无法把后台任务纳入生命周期",
                    );
                    if let Some(g) = settlement.as_mut() {
                        g.settle(crate::trace::Outcome::Err(err.code().into()), false);
                    }
                    sink.fail_error(err);
                    return Ok(stream);
                };
                let cancel = cancel_slot.full_token().child();
                let task_cancel = cancel.clone();
                let task_sink = sink.clone();
                // 提供者任务归属于**调用点 fiber**：
                // - 丢弃流 ⇒ `AsyncStream::drop` 发取消，不再让它跑副作用；
                // - `App::close` / 卸载 ⇒ `Fiber::dispose_native_tasks` 取消并等待；
                // - future 在后台任务中 panic ⇒ 守卫自动 `fail_error(StreamError::TaskAborted)`，避免静默变成 `Ok(None)` EOF。
                //
                // 用共享槽做可失败交接：若 `spawn_native_task` 失败并丢弃未启动的 future，
                // 守卫仍归调用侧所有，不会误触发 `CallSettlementGuard::drop("host_cancel")`。
                let shared_settlement = settlement
                    .take()
                    .map(|g| Arc::new(std::sync::Mutex::new(Some(g))));
                let task_settlement = shared_settlement.clone();
                if let Err(err) = fiber.spawn_native_task(cancel.clone(), async move {
                    struct StreamTaskPanicGuard {
                        sink: crate::StreamSink,
                        settled: bool,
                        settlement: Option<Arc<std::sync::Mutex<Option<CallSettlementGuard>>>>,
                    }
                    impl StreamTaskPanicGuard {
                        fn settle_guard(
                            &mut self,
                            outcome: crate::trace::Outcome,
                            force_intercepted: Option<bool>,
                        ) {
                            if let Some(slot) = self.settlement.take() {
                                if let Some(mut g) =
                                    slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                                {
                                    let intercepted = force_intercepted.unwrap_or_else(|| {
                                        !g.entered_provider
                                            .load(std::sync::atomic::Ordering::Acquire)
                                    });
                                    g.settle(outcome, intercepted);
                                }
                            }
                        }
                    }
                    impl Drop for StreamTaskPanicGuard {
                        fn drop(&mut self) {
                            if !self.settled {
                                let err = crate::StreamError::new(
                                    crate::StreamErrorKind::TaskAborted,
                                    "流式服务执行异常终止（panic 或任务被中止）",
                                );
                                self.settle_guard(
                                    crate::trace::Outcome::Err(err.code().into()),
                                    None,
                                );
                                if !self.sink.is_finished() {
                                    self.sink.fail_error(err);
                                }
                            }
                        }
                    }
                    let mut guard = StreamTaskPanicGuard {
                        sink: task_sink.clone(),
                        settled: false,
                        settlement: task_settlement,
                    };
                    // 取消是**已经发生的事实**时必须先结算：`select!` 默认随机轮询，
                    // 取消与结果同时就绪时可能先跑业务 future，让已经丢弃的流继续
                    // 执行副作用。先同步检查一次，再让 select 的取消分支固定优先。
                    if task_cancel.is_cancelled() {
                        let err = crate::StreamError::new(
                            crate::StreamErrorKind::Cancelled,
                            "流式调用已取消：调用方或生命周期已关闭",
                        );
                        guard.settle_guard(crate::trace::Outcome::Err(err.code().into()), None);
                        task_sink.fail_error(err);
                        guard.settled = true;
                        return;
                    }
                    tokio::select! {
                        biased;
                        _ = task_cancel.cancelled() => {
                            let err = crate::StreamError::new(
                                crate::StreamErrorKind::Cancelled,
                                "流式调用已取消：调用方或生命周期已关闭",
                            );
                            guard.settle_guard(
                                crate::trace::Outcome::Err(err.code().into()),
                                None,
                            );
                            task_sink.fail_error(err);
                            guard.settled = true;
                        }
                        result = future => {
                            match result {
                                Ok(()) => {
                                    let outcome = match task_sink.failed_code() {
                                        Some(code) => crate::trace::Outcome::Err(code),
                                        None => crate::trace::Outcome::Ok,
                                    };
                                    guard.settle_guard(outcome, Some(false));
                                }
                                Err(err) => {
                                    let code =
                                        crate::classify_error_code(err.as_ref(), "iface_error");
                                    guard.settle_guard(
                                        crate::trace::Outcome::Err(
                                            code.into_owned().into_boxed_str(),
                                        ),
                                        None,
                                    );
                                    task_sink.fail_error(err);
                                }
                            }
                            guard.settled = true;
                        }
                    }
                }) {
                    let stream_err = crate::StreamError::new(
                        crate::StreamErrorKind::LifecycleUnavailable,
                        format!("流式调用无法绑定到生命周期: {err}"),
                    );
                    if let Some(slot) = shared_settlement {
                        if let Some(mut g) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                            let intercepted = !g
                                .entered_provider
                                .load(std::sync::atomic::Ordering::Acquire);
                            g.settle(
                                crate::trace::Outcome::Err(stream_err.code().into()),
                                intercepted,
                            );
                        }
                    }
                    sink.fail_error(stream_err);
                    return Ok(stream);
                }
                stream.attach_call_cancel(cancel_slot);
                stream.attach_cancel(cancel);
                Ok(stream)
            }
        }
    }

    fn prepare_iface_call(
        self: &Ctx,
        service: &str,
        method: &str,
        opts: CallOptions,
        is_stream: bool,
    ) -> Result<PreparedIfaceCall> {
        let traced = self.store.has_trace_sink();
        let has_interceptors = self.store.has_call_interceptors();
        let started = std::time::Instant::now();
        let correlation_id = self
            .correlation_id
            .clone()
            .or_else(crate::trace::current_correlation_id);
        let parent_call_id = if traced || has_interceptors {
            crate::trace::current_call_id()
        } else {
            0
        };
        let caller = self.caller_identity();
        if self.store.has_call_auth_hook() {
            if let Err(err) = self.store.authorize_call(&caller, service, method) {
                if traced {
                    self.store.record_trace(crate::trace::failed(
                        format!("{service}.{method}"),
                        parent_call_id,
                        caller.fiber_uid,
                        correlation_id,
                        service,
                        "host_unauthorized",
                        started,
                    ));
                }
                return Err(err as crate::Error);
            }
        }
        let caller_uid = self
            .fiber_opt()
            .map(|fiber| fiber.uid())
            .unwrap_or_else(|| {
                if self.has_attached_fiber() {
                    crate::fiber::UID_DISPOSED
                } else {
                    crate::fiber::UID_ROOT
                }
            });
        if opts
            .cancel
            .as_ref()
            .is_some_and(crate::CancelToken::is_cancelled)
        {
            if traced {
                self.store.record_trace(crate::trace::failed(
                    format!("{service}.{method}"),
                    parent_call_id,
                    caller_uid,
                    correlation_id,
                    service,
                    "host_cancel",
                    started,
                ));
            }
            return Err(pre_dispatch_cancel_error(service, method));
        }
        let (iface, caller_meta, callee_fiber) = match self.iface_target_with_owner(service) {
            Ok(triple) => triple,
            Err(err) => {
                if traced {
                    self.store.record_trace(crate::trace::failed(
                        format!("{service}.{method}"),
                        parent_call_id,
                        caller_uid,
                        correlation_id,
                        service,
                        "resolve_failed",
                        started,
                    ));
                }
                return Err(err);
            }
        };
        let callee_gen = callee_fiber
            .as_ref()
            .map(|fiber| fiber.generation_cancel_token())
            .filter(|token| !token.is_cancelled());
        let (callee_uid, callee_plugin) = callee_fiber
            .as_ref()
            .map(|fiber| (fiber.uid(), fiber.name().to_string()))
            .unwrap_or_else(|| (0, service.to_string()));
        let call_id = if traced || has_interceptors {
            self.store.alloc_native_call_id()
        } else {
            0
        };
        let cancel_slot = Arc::new(CallCancelSlot::new(opts.cancel, callee_gen));
        let call_variant_slot = Arc::new(std::sync::OnceLock::new());
        let invocation = if has_interceptors {
            Some(crate::CallInvocation {
                service: Arc::from(service),
                version: iface.version(),
                method: Arc::from(method),
                is_stream,
                call_id,
                parent_call_id,
                caller: caller.clone(),
                callee_uid,
                callee_plugin: Arc::from(callee_plugin.as_str()),
                correlation_id: correlation_id.clone(),
                caller_meta: caller_meta.clone(),
            })
        } else {
            None
        };
        let call_ctx = CallContext {
            caller_meta,
            caller,
            correlation_id: correlation_id.clone(),
            call_id,
            parent_call_id,
            cancel_slot: cancel_slot.clone(),
            variant_sha256: Arc::clone(&call_variant_slot),
        };
        Ok(PreparedIfaceCall {
            started,
            traced,
            has_interceptors,
            correlation_id,
            caller_uid,
            callee_uid,
            callee_plugin,
            call_id,
            parent_call_id,
            iface,
            cancel_slot,
            call_variant_slot,
            call_ctx,
            invocation,
        })
    }

    /// 解析一个可调用服务，并算出**调用点**的合并元数据及提供方 fiber。
    ///
    /// `call_iface` 与 `call_iface_stream` 共用这一条解析链，于是两者的失败面
    /// 完全一致（同一句话解释"为什么调用不了"）。
    #[allow(clippy::type_complexity)]
    fn iface_target_with_owner(
        self: &Ctx,
        service: &str,
    ) -> Result<(
        Arc<dyn crate::ExternService>,
        Option<Config>,
        Option<Arc<Fiber>>,
    )> {
        let (value, owner) = self.store.resolve_with_owner(self, service)?;
        let Some(iface) = value.adapter() else {
            return Err(format!(
                "service \"{service}\" 不是可调用接口：它既不是 ctx.provide_iface() 注册的接口，\
                 也没有 JSON 面。提供方需要用其中之一把它暴露成可调用服务\
                 （typed 服务由 `#[cordis::service]` 的 provide 自动挂上 JSON 面）"
            )
            .into());
        };
        // M3（通道 ①）：提供者侧读到的那个实参在**调用时**算——`merge(声明 d, ι)`，右偏。
        // 在调用点上算（而不是注册时）是语义的一部分：同一条链上的两次调用
        // 可以带不同的 use-site 元数据，谁也不需要被重启。
        let caller_meta = self.resolve_caller_meta(service);
        Ok((iface, caller_meta, owner))
    }

    /// 版本与方法的逐层校验（`call_iface` / `call_iface_stream` 共用一条判据）。
    fn check_iface_call(
        iface: &Arc<dyn crate::ExternService>,
        service: &str,
        version: u32,
        method: &str,
    ) -> Result<()> {
        let offered = iface.version();
        if version > offered {
            return Err(crate::IfaceVersionMismatch {
                service: service.to_string(),
                requested: version,
                offered,
            }
            .into());
        }
        if !iface.has_method(method) {
            let methods = iface.methods();
            return Err(format!(
                "service \"{service}\" 没有方法 \"{method}\"；可用方法: {methods:?}"
            )
            .into());
        }
        Ok(())
    }

    /// 见 [`ResolvedConfig`]：引擎便利通道（M3 通道 ②）。
    ///
    /// 根 ctx（没有 fiber）给空值——它不是任何插件的调用点。
    pub fn resolved_config(&self) -> ResolvedConfig {
        let Some(fiber) = self.fiber_opt() else {
            return ResolvedConfig::default();
        };
        let services = fiber
            .inject_names()
            .into_iter()
            .map(|name| {
                let merged = self.resolve_caller_meta(&name).unwrap_or(Config::Null);
                (name, merged)
            })
            .collect();
        ResolvedConfig {
            plugin: fiber.resolved(),
            services,
        }
    }

    // ---------------------------------------------------------------- 事件

    /// 注册事件监听器。监听器由**调用者 fiber** 拥有（卸载即摘除）。
    ///
    /// 注意：注册本身可能被**同步监听器钩子链**接管（M3-1）——比如
    /// `ctx.on("internal/update", …)` 会被路由成 fiber 的行内钩子（只对该 fiber 生效）。
    /// 见 [`Store::hook_listener`](crate::Store::hook_listener)。
    pub fn on<F>(self: &Ctx, name: &str, handler: F) -> Disposable
    where
        F: Fn(crate::event::Call) -> BoxFuture<Ret> + Send + Sync + 'static,
    {
        self.store.on(self, name, Arc::new(handler), false, false)
    }

    pub fn on_with<F>(self: &Ctx, name: &str, handler: F, prepend: bool, global: bool) -> Disposable
    where
        F: Fn(crate::event::Call) -> BoxFuture<Ret> + Send + Sync + 'static,
    {
        self.store
            .on(self, name, Arc::new(handler), prepend, global)
    }

    /// 只触发一次的监听器：触发后**自动摘除**（对应 `events.ts:173-179`——
    /// 包装器先 `dispose()` 再调用原监听器）。
    ///
    /// 返回的句柄可以提前摘除；提前摘除后再触发不会跑，
    /// 触发之后再手动摘除是**安全空操作**（幂等）。
    pub fn once<F>(self: &Ctx, name: &str, handler: F) -> Disposable
    where
        F: Fn(crate::event::Call) -> BoxFuture<Ret> + Send + Sync + 'static,
    {
        // 句柄与被包装的监听器互相需要（注册完才有句柄），用一个共享槽解这个环。
        let handler: Arc<F> = Arc::new(handler);
        let slot: Arc<Mutex<Option<Disposable>>> = Arc::new(Mutex::new(None));
        let fired = Arc::new(AtomicBool::new(false));
        let slot_in = slot.clone();
        let fired_in = fired.clone();
        let handler_in = handler.clone();
        let inner = self.on(name, move |call: crate::event::Call| {
            let slot = slot_in.clone();
            let fired = fired_in.clone();
            let handler = handler_in.clone();
            Box::pin(async move {
                // `once` 的"恰好一次"不能只靠 `slot.take()`：注册完成前到达的派发
                // 会看到 slot 还是 None，随后 hook 仍在表里，下一次派发就会再跑一次。
                // `fired` 覆盖这个窗口；slot 为空时直接不表态。
                if fired.swap(true, Ordering::SeqCst) {
                    return if call.next.is_linked() {
                        call.next.call(call.args).await
                    } else {
                        None
                    };
                }
                let taken = slot.lock().unwrap().take();
                if let Some(disposable) = taken {
                    disposable.run().await;
                }
                (handler)(call).await
            })
        });
        {
            let mut guard = slot.lock().unwrap();
            if fired.load(Ordering::SeqCst) {
                // 注册完成前已触发过一次：直接回收 `inner`，避免 hook 滞留在表里。
                drop(guard);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        inner.run().await;
                    });
                } else {
                    // 无 Tokio 运行时：Store::on 的 disposer 是同步完成的，单次 poll 即可摘除。
                    let fut = inner.run();
                    tokio::pin!(fut);
                    let waker = std::task::Waker::noop();
                    let mut cx = std::task::Context::from_waker(waker);
                    let _ = std::future::Future::poll(fut, &mut cx);
                }
            } else {
                *guard = Some(inner);
            }
        }

        let slot_out = slot;
        let fired_out = fired;
        Disposable::new(move || {
            Box::pin(async move {
                fired_out.store(true, Ordering::SeqCst);
                let taken = slot_out.lock().unwrap().take();
                if let Some(disposable) = taken {
                    disposable.run().await;
                }
            })
        })
    }

    pub fn emit(self: &Ctx, name: &str, args: Args) -> BoxFuture<()> {
        let ctx = self.clone();
        let name = name.to_string();
        Box::pin(async move {
            ctx.store
                .dispatch(Mode::Emit, &name, &ctx, args, None, None)
                .await;
        })
    }

    /// 五种调度都返回 `'static` 的未来（内部持有事件名），
    /// 这样它们可以被塞进任何地方（跨 ABI 的兜底路径、后台任务、组合器），
    /// 而不会把生命周期绑在调用点的字符串上。
    pub fn parallel(self: &Ctx, name: &str, args: Args) -> BoxFuture<Ret> {
        let ctx = self.clone();
        let name = name.to_string();
        Box::pin(async move {
            ctx.store
                .dispatch(Mode::Parallel, &name, &ctx, args, None, None)
                .await
        })
    }

    pub fn serial(self: &Ctx, name: &str, args: Args) -> BoxFuture<Ret> {
        let ctx = self.clone();
        let name = name.to_string();
        Box::pin(async move {
            ctx.store
                .dispatch(Mode::Serial, &name, &ctx, args, None, None)
                .await
        })
    }

    pub fn bail(self: &Ctx, name: &str, args: Args) -> BoxFuture<Ret> {
        let ctx = self.clone();
        let name = name.to_string();
        Box::pin(async move {
            ctx.store
                .dispatch(Mode::Bail, &name, &ctx, args, None, None)
                .await
        })
    }

    /// 环绕中间件。`tail` 是链尾，不调用 `next` 即短路。
    pub fn waterfall(
        self: &Ctx,
        name: &str,
        args: Args,
        tail: Option<BoxFuture<Ret>>,
        filter: Option<Filter>,
    ) -> BoxFuture<Ret> {
        let ctx = self.clone();
        let name = name.to_string();
        self.store
            .dispatch(Mode::Waterfall, &name, &ctx, args, tail, filter.as_ref())
    }

    pub fn hook_count(&self, name: &str) -> usize {
        self.store.hook_count(name)
    }

    // ---------------------------------------------------------------- fiber

    pub fn effect<F>(self: &Ctx, setup: F) -> Disposable
    where
        F: FnOnce(Ctx) -> Disposable + Send + 'static,
    {
        self.fiber().effect(setup)
    }

    /// 返回绑定到本上下文所属 fiber **当前装载代次**的 [`crate::CancelToken`]。
    ///
    /// 若本上下文没有活跃 fiber（或所属 fiber 正在卸载/已处置），立即返回已取消的令牌。
    pub fn generation_cancel_token(&self) -> crate::CancelToken {
        self.fiber_opt()
            .map(|fiber| fiber.generation_cancel_token())
            .unwrap_or_else(crate::CancelToken::already_cancelled)
    }

    /// 在本上下文所属 fiber 的生命周期内启动一条受管后台任务。
    ///
    /// - 任务收到一个 [`crate::CancelToken`]；所属 fiber 卸载、装载失败或 `App::close()` 时，
    ///   内核会先关闭新任务闸门，再取消全部在飞任务并等待它们退出，然后才卸载依赖者与恢复栈。
    /// - 任务正常结束或 panic 后会自动摘除，不会在长期存活的 fiber 上线性累积。
    /// - 遵循 ADR 0009 §2.2：自动继承当前上下文或宿主调用作用域的 `correlation_id`。
    /// - 返回的 [`crate::CancelToken`] 与任务内收到的令牌共享状态，可用于提前取消单条任务。
    pub fn spawn_scoped<F, Fut>(
        self: &Ctx,
        task: F,
    ) -> std::result::Result<crate::CancelToken, crate::SpawnScopedError>
    where
        F: FnOnce(crate::CancelToken) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let Some(fiber) = self.fiber_opt() else {
            return Err(crate::SpawnScopedError::InactiveFiber);
        };
        let correlation_id = self
            .correlation_id
            .clone()
            .or_else(crate::trace::current_correlation_id);
        fiber.spawn_scoped_inner(correlation_id, task)
    }

    /// 挂一个插件实例；已处置/脱离的上下文返回可读错误，而不是 panic。
    ///
    /// 这是 [`Ctx::plugin`] 的可检查版本。竞态窗口里父 fiber 可能刚好进入
    /// `UNLOADING`：此时返回的 fiber 会以 `FAILED` 收敛，`settle()` 能看到错误。
    pub fn try_plugin(
        self: &Ctx,
        plugin: Arc<dyn Plugin>,
        config: Config,
    ) -> std::result::Result<Arc<Fiber>, String> {
        match self.fiber_opt() {
            Some(fiber)
                if !fiber.is_disposed()
                    && !matches!(fiber.state(), FiberState::Disposed | FiberState::Unloading) => {}
            _ => {
                return Err(
                    "cannot mount plugin on a disposed context（上下文已经关闭或父 fiber 已离开）"
                        .into(),
                );
            }
        }
        let inject = plugin.inject();
        Ok(self.store.plugin(self, plugin, config, inject))
    }

    /// 挂一个插件实例。**不等待它激活**——`await` 返回的 future 即可等它收敛。
    ///
    /// 对已处置上下文会 panic；需要可恢复错误时用 [`Ctx::try_plugin`]。
    pub fn plugin(self: &Ctx, plugin: Arc<dyn Plugin>, config: Config) -> Arc<Fiber> {
        self.try_plugin(plugin, config)
            .unwrap_or_else(|err| panic!("{err}"))
    }

    /// 挂一个插件并等它稳定；失败会返回错误。
    pub fn plugin_and_await(
        self: &Ctx,
        plugin: Arc<dyn Plugin>,
        config: Config,
    ) -> BoxFuture<Result<Arc<Fiber>>> {
        let fiber = self.plugin(plugin, config);
        Box::pin(async move {
            fiber.settle().await;
            match fiber.error() {
                Some(err) => Err(err.into()),
                None => Ok(fiber),
            }
        })
    }

    /// 迟绑定依赖：依赖齐了就执行 `callback`，依赖消失则自动卸载、回来再重跑。
    /// 这是表达"可选能力"的标准手法（对应 `ctx.inject(['attachments'], ...)`）。
    pub fn inject<F>(self: &Ctx, inject: Inject, callback: F) -> Arc<Fiber>
    where
        F: Fn(Ctx) -> BoxFuture<Result<()>> + Send + Sync + 'static,
    {
        let plugin = Arc::new(crate::FnPlugin {
            name: "ctx.inject",
            key: crate::store::unique_key("ctx.inject"),
            inject,
            validator: None,
            f: Arc::new(move |ctx, _config| callback(ctx)),
        });
        self.plugin(plugin, Config::Null)
    }

    pub fn log(&self, level: Level, message: &str) {
        let name = self
            .fiber_opt()
            .map(|f| f.name())
            .unwrap_or_else(|| "root".to_string());
        self.store.log(level, &name, message);
    }

    pub fn is_active(&self) -> bool {
        self.fiber_opt()
            .map(|f| f.state() == FiberState::Active)
            .unwrap_or(false)
    }
}

struct CallSettlementGuard {
    store: Arc<Store>,
    iface: Arc<dyn crate::ExternService>,
    call_variant_slot: Arc<std::sync::OnceLock<Arc<str>>>,
    name: String,
    call_id: u64,
    parent_call_id: u64,
    caller_uid: u64,
    callee_uid: u64,
    callee_plugin: String,
    correlation_id: Option<Arc<str>>,
    started: std::time::Instant,
    traced: bool,
    record_native: bool,
    interceptors: Option<Vec<Arc<dyn crate::CallInterceptor>>>,
    invocation: Option<crate::CallInvocation>,
    entered_provider: Arc<std::sync::atomic::AtomicBool>,
    settled: bool,
}

impl CallSettlementGuard {
    fn settle(&mut self, outcome: crate::trace::Outcome, intercepted_before_provider: bool) {
        if self.settled {
            return;
        }
        self.settled = true;
        let elapsed = self.started.elapsed();
        if let (Some(chain), Some(inv)) = (self.interceptors.as_deref(), self.invocation.as_ref()) {
            crate::interceptor::run_after_interceptors(chain, inv, &outcome, elapsed);
        }
        let should_trace = if intercepted_before_provider {
            self.traced
        } else {
            self.record_native
        };
        if should_trace {
            let variant_sha256 = if intercepted_before_provider {
                None
            } else {
                self.call_variant_slot
                    .get()
                    .cloned()
                    .or_else(|| self.iface.variant_sha256())
            };
            let corr = self
                .correlation_id
                .clone()
                .or_else(crate::trace::current_correlation_id);
            self.store.record_trace(crate::trace::TraceRecord {
                ts_ms: crate::trace::now_ms(),
                name: std::mem::take(&mut self.name).into_boxed_str(),
                call_id: self.call_id,
                parent_call_id: self.parent_call_id,
                caller_uid: self.caller_uid,
                callee_uid: self.callee_uid,
                callee_plugin: std::mem::take(&mut self.callee_plugin).into_boxed_str(),
                correlation_id: corr,
                variant_sha256,
                elapsed,
                outcome,
            });
        }
    }
}

impl Drop for CallSettlementGuard {
    fn drop(&mut self) {
        if !self.settled {
            let intercepted = !self
                .entered_provider
                .load(std::sync::atomic::Ordering::Acquire);
            self.settle(
                crate::trace::Outcome::Err("host_cancel".into()),
                intercepted,
            );
        }
    }
}
