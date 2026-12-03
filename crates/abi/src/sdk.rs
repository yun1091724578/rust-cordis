//! 插件侧 SDK：把 C ABI 的样板全部藏起来，让插件作者写的是普通 Rust。
//!
//! 用法（插件 crate 的 `lib.rs`）。下面这段是**真编译**的 doctest（`cordis_plugin!`
//! 生成模块级 `static` 与 `#[no_mangle]` 入口，所以用 `# fn main() {}` 阻止 rustdoc 把
//! 整段塞进 `fn main` 里）：
//! ```rust
//! # fn main() {}
//! use serde_json::{json, Value};
//! use std::sync::Arc;
//!
//! cordis_abi::cordis_plugin! {
//!     name: "hello",
//!     inject: ["greeting"],
//!     apply: |ctx, _config| {
//!         // 接口方法体是**同步**函数（`Arc<dyn Fn(Json, Option<Json>) -> …>`），
//!         // 所以要 `Arc::new` 并写清参数类型。
//!         let gate: cordis_abi::sdk::IfaceFn = Arc::new(|args: Value, meta: Option<Value>| {
//!             // `meta` = 调用点上的 `d(k) ⊕ ι(k)`（M3，右偏）；没有元数据时是 `None`。
//!             let _ = (args, meta);
//!             Ok(json!({ "message": "hi" }))
//!         });
//!         ctx.provide_iface("hello.gate", 1, vec![("greet", gate)])?;
//!         ctx.call_iface("greeting", 1, "text", json!({}), |result| {
//!             eprintln!("结果是 {result:?}");
//!         })?;
//!         ctx.effect(|| { /* 释放资源 */ })?;
//!         Ok(())
//!     },
//! }
//! ```
//!
//! # 三条必须知道的约束
//! 1. **回调必须是同步函数**（返回 `Result<Json, String>`，不能返回 future）。
//!    这是 C ABI 与异步内核之间唯一的语义收窄；需要异步就用 `ctx.dispatch`。
//! 2. **跨 ABI 的值统一是 JSON**。Rust 进程内插件之间可以直接传 `Arc<T>`；
//!    越过 ABI 的一律降级。
//! 3. **一切注册都由宿主 fiber 拥有**，插件不需要记账：插件卸载时宿主会自动回收，
//!    并回调你注册的 `ctx.effect` 清理动作。

// clippy 1.98 会把已经是 `const { … }` 的初始化器继续报成“可改为 const”。
#![allow(clippy::missing_const_for_thread_local)]

use crate::{
    Blob, CtxAbortFn, CtxCallIfaceFn, CtxDispatchFn, CtxDisposeFn, CtxDisposeSelfFn, CtxEffectFn,
    CtxEmitFn, CtxFulfillFn, CtxGetFn, CtxInterceptFn, CtxIsolateFn, CtxNextFn, CtxOnFn,
    CtxProvideFn, CtxProvideIfaceFn, CtxRequireFn, CtxSetFn, CtxStreamCloseFn, CtxStreamFailFn,
    CtxStreamPushFn, CtxUseFn, HostApi, LogFn, Out, PluginDesc, ENTRY_SYMBOL, KIND_DISPATCH,
    KIND_IFACE, OP_APPLY, OP_CALLBACK, OP_CANCEL, OP_CAPABILITIES, OP_CLEANUP, OP_DISPOSE, OP_PING,
    OP_VOLATILE_APPLY, OP_VOLATILE_PATHS, STATUS_ERR, STATUS_OK, STATUS_PENDING,
    STATUS_STREAM_GONE, STATUS_TOO_SMALL, STATUS_UNSUPPORTED,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

mod registry;
#[cfg(test)]
mod tests;
mod volatile;

use registry::{registry, settle_inline, Dispatched};
pub use volatile::volatile;
use volatile::{
    apply_volatile, forget_volatile, seed_volatile, set_volatile_paths, volatile_paths,
    VolatileOwner,
};

pub type Json = Value;
pub type PluginResult = Result<(), String>;

/// 宿主调用在 `STATUS_TOO_SMALL` 时能否安全重放。
///
/// 协议允许宿主回填所需长度后重试，但**只有只读/幂等操作**能重试；
/// 写操作（注册、派发、provide、apply）在回写结果之前已经执行，重放会重复副作用。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Retry {
    Safe,
    Never,
}

/// 下一次重试的缓冲大小（等价于原来的 `out.len.max(cap * 2)`）：只防越界。
///
/// `needed` 来自宿主回填的 `out.len`，**不可信**：这里只挡住超过 `isize::MAX`
/// 的长度（那一类既分配不了，`vec![0u8; n]` 还会直接 panic），
/// **不设业务载荷上限**——业务值由宿主侧写入，大小不受这一层约束。
/// 真的大值交给 [`response_buffer`] 的可失败分配收场：分配不到是一条可读错误，
/// 不是 abort。翻倍用饱和乘法并夹到 `isize::MAX`：允许的长度可以接近上界，不能溢出。
fn retry_cap(needed: usize, current: usize) -> Result<usize, String> {
    if needed > isize::MAX as usize {
        return Err(format!(
            "宿主声明响应需要 {needed} 字节，超过地址空间上限（isize::MAX）；拒绝分配"
        ));
    }
    // 翻倍不能溢出（长度可以接近 isize::MAX）：结果仍落在可分配的上界之内。
    Ok(needed.max(current.saturating_mul(2).min(isize::MAX as usize)))
}

/// 一次响应的缓冲：**可失败**分配（重试长度来自宿主回填的 `usize`）。
fn response_buffer(cap: usize) -> Result<Vec<u8>, String> {
    let mut buffer: Vec<u8> = Vec::new();
    buffer
        .try_reserve_exact(cap)
        .map_err(|_| format!("插件无法为 {cap} 字节的宿主响应分配缓冲（分配器拒绝）"))?;
    buffer.resize(cap, 0);
    Ok(buffer)
}

/// 事件监听器 / 接口方法 / 派发续延的统一形态。
pub type Handler = Arc<dyn Fn(CallbackInput) -> Result<Json, String> + Send + Sync>;
/// **可挂起**的监听器（M2）：`Fn(入参, dispatch_id) -> Result<AsyncReply, String>`。
pub type AsyncHandler = Arc<dyn Fn(Vec<Json>, u64) -> Result<AsyncReply, String> + Send + Sync>;

/// 异步监听器的返回形态（M2，D3）。
#[derive(Debug, Clone, PartialEq)]
pub enum AsyncReply {
    /// 同步返回一个值：与 [`Ctx::on`] 的返回同义。
    Reply(Json),
    /// 挂起：稍后用 [`Ctx::fulfill`] 结算（每次派发**恰好结算一次**）。
    Pending,
}

/// 一次流式推送的结局（插件侧视角，ADR 0001 §5）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StreamPush {
    /// 块已被接受（进了窗口）。
    Sent,
    /// 窗口满了：**块没有被接受**，等 `on_credit` 给的额度再重推这一块。
    Pending,
    /// 这条流已经不在了（消费者离场 / 已收尾）：停手。
    Gone,
}

/// 宿主对"等着推"的回应（[`Ctx::stream_push`] 的 `on_credit` 参数）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StreamCredit {
    /// 腾出了 `window` 个位置：继续推。
    Window(usize),
    /// 这条流已经不在了：停手，别再推（与推送拿到 [`StreamPush::Gone`] 同义）。
    Gone,
}

/// 接口方法体：入参是 JSON，出参是 JSON。
///
/// 第二个参数是**调用点上的合并元数据** `d(k) ⊕ ι(k)`（M3，右偏；没有元数据时为 `None`）。
/// 内核只传递它、不裁决——访问控制、审计、按调用方切换行为都由提供者自己决定。
pub type IfaceFn = Arc<dyn Fn(Json, Option<Json>) -> Result<Json, String> + Send + Sync>;
/// **可挂起**的接口方法体（ADR 0001 §4）：第三个参数是这次入站回调的 `dispatch_id`。
///
/// 返回 `AsyncReply::Pending` ⇒ 宿主把这次调用挂起，直到 `ctx.fulfill(dispatch_id, value)`
/// 结算（与 `on_async` 的监听器是**同一套**机制：先登记后调用、卸载先排水）。
/// 于是"服务"和"事件"在异步这件事上没有差别——harness 的模型适配器/工具/日志
/// 都可以写成服务方法，而不必为了挂起能力改写成事件监听器。
pub type AsyncIfaceFn =
    Arc<dyn Fn(Json, Option<Json>, u64) -> Result<AsyncReply, String> + Send + Sync>;
pub type Cleanup = Box<dyn FnOnce() + Send>;
pub type ApplyFn = dyn Fn(&Ctx, Json) -> PluginResult + Send + Sync;

/// 宿主回调进来的载荷。
pub struct CallbackInput {
    pub kind: CallbackKind,
    /// 事件名，或（`kind == Iface` 时）服务名。
    pub event: String,
    /// 方法名（`kind == Iface` 时有效）。
    pub method: Option<String>,
    pub args: Vec<Json>,
    /// 本次派发的 id（M2）：挂起后用它 [`Ctx::fulfill`] 结算。
    /// 旧宿主不下发这个字段时为 0（挂起因此不可用——但那本来也不支持）。
    pub dispatch_id: u64,
    /// **调用点上的合并元数据** `d(k) ⊕ ι(k)`（M3，右偏）——只对接口方法派发有意义。
    ///
    /// 调用方（或宿主）没带元数据时是 `None`：**不编造空对象**，
    /// 让提供者能区分"没有元数据"与"元数据是 `{}`"。
    pub meta: Option<Json>,
}

impl CallbackInput {
    fn parse(payload: &Json) -> Self {
        let kind = match payload.get("kind").and_then(|v| v.as_str()) {
            Some(KIND_IFACE) => CallbackKind::Iface,
            Some(KIND_DISPATCH) => CallbackKind::Dispatch,
            _ => CallbackKind::Event,
        };
        Self {
            kind,
            event: payload
                .get("event")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            method: payload
                .get("method")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            args: payload
                .get("args")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default(),
            dispatch_id: payload
                .get("dispatch_id")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            meta: payload
                .get("meta")
                .cloned()
                .filter(|value| !value.is_null()),
        }
    }

    /// 接口方法的入参（单个 JSON）。
    pub fn arg(&self) -> Json {
        self.args.first().cloned().unwrap_or(Json::Null)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CallbackKind {
    Event,
    Iface,
    Dispatch,
}

/// 插件侧持有的宿主函数表 + 本次调用的上下文句柄。
#[derive(Clone, Copy)]
pub struct Ctx {
    host: &'static HostApi,
    handle: u64,
    owner: u64,
}

/// 读一个尾追加函数前的存在性判断。
///
/// `attach` 已经把宿主表按 `host.size` **拷**进插件自有副本（copy-on-attach，
/// G15），所以这里的 `host.field_at` 比较的是**副本里**的 `size`——语义上它区分的
/// 不再是「能不能安全读」（副本永远是全尺寸、零初始化的），而是「宿主当场的
/// 版本到底提供没提供这个函数」。越界读在这个结构下**无从发生**，但保留
/// size 比较能让"宿主不支持"与"宿主支持但关闭"继续区分下去。
macro_rules! api {
    ($host:expr, $field:ident, $ty:ty) => {
        unsafe {
            $host
                .field_at::<Option<$ty>>(std::mem::offset_of!(HostApi, $field))
                .flatten()
        }
    };
}

impl Ctx {
    pub fn handle(&self) -> u64 {
        self.handle
    }

    fn get_fn(&self) -> Option<CtxGetFn> {
        api!(self.host, ctx_get, CtxGetFn)
    }
    fn require_fn(&self) -> Option<CtxRequireFn> {
        api!(self.host, ctx_require, CtxRequireFn)
    }
    fn set_fn(&self) -> Option<CtxSetFn> {
        api!(self.host, ctx_set, CtxSetFn)
    }
    fn provide_fn(&self) -> Option<CtxProvideFn> {
        api!(self.host, ctx_provide, CtxProvideFn)
    }
    fn on_fn(&self) -> Option<CtxOnFn> {
        api!(self.host, ctx_on, CtxOnFn)
    }
    fn effect_fn(&self) -> Option<CtxEffectFn> {
        api!(self.host, ctx_effect, CtxEffectFn)
    }
    fn emit_fn(&self) -> Option<CtxEmitFn> {
        api!(self.host, ctx_emit, CtxEmitFn)
    }
    fn log_fn(&self) -> Option<LogFn> {
        api!(self.host, log, LogFn)
    }
    fn provide_iface_fn(&self) -> Option<CtxProvideIfaceFn> {
        api!(self.host, ctx_provide_iface, CtxProvideIfaceFn)
    }
    fn call_iface_fn(&self) -> Option<CtxCallIfaceFn> {
        api!(self.host, ctx_call_iface, CtxCallIfaceFn)
    }
    fn dispatch_fn(&self) -> Option<CtxDispatchFn> {
        api!(self.host, ctx_dispatch, CtxDispatchFn)
    }
    fn isolate_fn(&self) -> Option<CtxIsolateFn> {
        api!(self.host, ctx_isolate, CtxIsolateFn)
    }
    fn intercept_fn(&self) -> Option<CtxInterceptFn> {
        api!(self.host, ctx_intercept, CtxInterceptFn)
    }
    fn use_fn(&self) -> Option<CtxUseFn> {
        api!(self.host, ctx_use, CtxUseFn)
    }
    fn dispose_fn(&self) -> Option<CtxDisposeFn> {
        api!(self.host, ctx_dispose, CtxDisposeFn)
    }
    fn dispose_self_fn(&self) -> Option<CtxDisposeSelfFn> {
        api!(self.host, ctx_dispose_self, CtxDisposeSelfFn)
    }

    /// M2：结算一个挂起的入站续延（#17）。
    fn fulfill_fn(&self) -> Option<CtxFulfillFn> {
        api!(self.host, ctx_fulfill, CtxFulfillFn)
    }

    /// M2b：续跑 waterfall 的剩余链（#18）。
    fn next_fn(&self) -> Option<CtxNextFn> {
        api!(self.host, ctx_next, CtxNextFn)
    }

    /// M2c：取消一次在飞派发（#19）。
    fn abort_fn(&self) -> Option<CtxAbortFn> {
        api!(self.host, ctx_abort, CtxAbortFn)
    }

    /// 流：往这次派发对应的流里推一块（#20）。
    fn stream_push_fn(&self) -> Option<CtxStreamPushFn> {
        api!(self.host, ctx_stream_push, CtxStreamPushFn)
    }

    /// 流：正常收尾（#21）。
    fn stream_close_fn(&self) -> Option<CtxStreamCloseFn> {
        api!(self.host, ctx_stream_close, CtxStreamCloseFn)
    }

    /// 流：纯文本失败收尾（#22）。
    fn stream_fail_fn(&self) -> Option<CtxStreamFailFn> {
        api!(self.host, ctx_stream_fail, CtxStreamFailFn)
    }

    /// 流：结构化错误载荷失败收尾（#23，`ErrorPayload` JSON 线格式）。
    fn stream_fail_payload_fn(&self) -> Option<CtxStreamFailFn> {
        api!(self.host, ctx_stream_fail_payload, CtxStreamFailFn)
    }

    /// 读服务（`ctx.get(name)` 的可选探测语义）。
    ///
    /// `None` 表示"不可用"，**不是错误**：服务不存在、提供者未就绪，但也可能来自
    /// **读取本身失败**（例如宿主申报的长度越界、插件侧缓冲分配失败）。需要可诊断的
    /// 原因（`code` / `category` / `certainty`）时用 [`Ctx::require`] 或
    /// [`Ctx::require_detailed`]。
    pub fn get(&self, name: &str) -> Option<Json> {
        let api = self.get_fn()?;
        let raw = self
            .invoke_read(|out| unsafe { api(self.handle, Blob::new(name.as_bytes()), out) })
            .ok()?;
        let parsed: Json = serde_json::from_slice(&raw).ok()?;
        if parsed
            .get("missing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return None;
        }
        Some(parsed.get("value").cloned().unwrap_or(Json::Null))
    }

    /// 读一个**必需**服务：未声明 `inject`、提供者未就绪、跨隔离域都会给出可读错误。
    ///
    /// 与 [`Ctx::get`] 的分工是"断言 vs 探测"：可选能力用 `get`（`None` = 不可用），
    /// 缺了就干不成事的依赖用 `require`——错在哪、为什么，都在消息里。
    /// 另外 `require` 读的是 committed 快照：**组件在自己的拆除过程中也能读到依赖**，
    /// 这对"卸载时要回调依赖做收尾"的插件是必需的。
    pub fn require(&self, name: &str) -> Result<Json, String> {
        self.require_detailed(name).map_err(|payload| payload.error)
    }

    /// [`Ctx::require`] 的详细版本：保留宿主返回的 `code/category/certainty/retry/detail`。
    #[allow(clippy::result_large_err)]
    pub fn require_detailed(&self, name: &str) -> Result<Json, crate::ErrorPayload> {
        let api = self.require_fn().ok_or_else(|| {
            protocol_error(
                "宿主不支持 ctx_require：请升级宿主，或改用 ctx.get 做可选探测",
                "host_unsupported",
            )
        })?;
        let raw = self.invoke_read_detail(|out| unsafe {
            api(self.handle, Blob::new(name.as_bytes()), out)
        })?;
        let parsed: Json = serde_json::from_slice(&raw).map_err(|err| {
            protocol_error(
                format!("宿主 ctx_require 回复不是合法 JSON: {err}"),
                "host_bad_reply",
            )
        })?;
        Ok(parsed.get("value").cloned().unwrap_or(Json::Null))
    }

    /// 覆盖**自己提供的**服务值（对应 JS 的 `ctx.set(name, value)`）。
    ///
    /// 两条硬约束与内核一致：名字没 `provide` 过 → `without provide`；
    /// 实现者不是自己 → `in multiple fibers`。换的是**值**，不是身份——
    /// 所以不会触发依赖者重载（上游语义同样如此）。
    pub fn set(&self, name: &str, value: Json) -> PluginResult {
        self.set_detailed(name, value)
            .map_err(|payload| payload.error)
    }

    /// [`Ctx::set`] 的详细版本：保留宿主返回的结构化错误。
    #[allow(clippy::result_large_err)]
    pub fn set_detailed(&self, name: &str, value: Json) -> Result<(), crate::ErrorPayload> {
        let api = self
            .set_fn()
            .ok_or_else(|| protocol_error("宿主不支持 ctx_set：请升级宿主", "host_unsupported"))?;
        let payload = value.to_string();
        self.invoke_detail(|out| unsafe {
            api(
                self.handle,
                Blob::new(name.as_bytes()),
                Blob::new(payload.as_bytes()),
                out,
            )
        })
        .map(|_| ())
    }

    /// 派生一个 realm 隔离的子 context（#12）。`key` 是隔离键，`label`
    /// 为空时是调用方私有域，非空时是具名共享域。返回**派生句柄**
    /// （`bit63=1`）：通过它做 `get`/`require` 读的是隔离域内的值；
    /// 随调用方实例注销一并回收。
    pub fn isolate(&self, key: &str, label: &str) -> Result<u64, String> {
        let api = self
            .isolate_fn()
            .ok_or("宿主不支持 ctx_isolate：请升级宿主，或改用宿主配置的 isolate 声明")?;
        let raw = self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(key.as_bytes()),
                Blob::new(label.as_bytes()),
                out,
            )
        })?;
        parse_handle(&raw, "isolate")
    }

    /// 派生一个 intercept 子 context（#13）。`metadata` 由宿主存住，
    /// 供子 context 读取；真正的拦截消费点在 M3。
    pub fn intercept(&self, key: &str, metadata: Json) -> Result<u64, String> {
        let api = self
            .intercept_fn()
            .ok_or("宿主不支持 ctx_intercept：请升级宿主，或改用宿主配置的 intercept 声明")?;
        let payload = metadata.to_string();
        let raw = self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(key.as_bytes()),
                Blob::new(payload.as_bytes()),
                out,
            )
        })?;
        parse_handle(&raw, "intercept")
    }

    /// 同 [`Ctx::intercept`]，但**把派生句柄包成一个可用的 `Ctx`**（M3）：
    /// 从这个 ctx 发起的服务调用会带上这条链上的元数据（提供者侧读到的
    /// `d(k) ⊕ ι(k)` 因此含它）。要回收句柄就用 [`Ctx::dispose`]。
    pub fn intercept_ctx(&self, key: &str, metadata: Json) -> Result<Ctx, String> {
        let handle = self.intercept(key, metadata)?;
        Ok(Ctx {
            host: self.host,
            handle,
            owner: self.owner,
        })
    }

    /// 挂一个子组件（#14）。`url` 交给宿主的 `PluginSource` 解析；
    /// `"@native:<name>"` 走宿主进程级 `NativeRegistry`。新 fiber 是
    /// 调用方 fiber 的一个 effect：**父 dispose ⇒ 子 dispose**。
    pub fn use_child(&self, url: &str, config: Json) -> Result<u64, String> {
        let api = self
            .use_fn()
            .ok_or("宿主不支持 ctx_use：请升级宿主，或改用宿主配置的子组件声明")?;
        let payload = config.to_string();
        let raw = self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(url.as_bytes()),
                Blob::new(payload.as_bytes()),
                out,
            )
        })?;
        parse_handle(&raw, "use")
    }

    /// 回收一个派生 ctx 句柄或子 fiber 句柄（#15）。子 fiber 会真的被
    /// dispose（走既有的 loader 行状态机制）；isolate/intercept 派生句柄
    /// 只是撤销。卸载自己请用 [`Ctx::dispose_self`]。
    pub fn dispose(&self, target: u64) -> PluginResult {
        let api = self
            .dispose_fn()
            .ok_or("宿主不支持 ctx_dispose：请升级宿主")?;
        let payload = serde_json::json!({ "handle": target }).to_string();
        self.invoke(|out| unsafe { api(self.handle, Blob::new(payload.as_bytes()), out) })
            .map(|_| ())
    }

    /// 卸载调用者自己（#16）：宿主把本插件所在 loader 行标记 disabled
    /// 并**持久化**——绝不会静默消失。
    pub fn dispose_self(&self) -> PluginResult {
        let api = self
            .dispose_self_fn()
            .ok_or("宿主不支持 ctx_dispose_self：请升级宿主")?;
        self.invoke(|out| unsafe { api(self.handle, out) })
            .map(|_| ())
    }

    /// 结算一个**挂起**的入站续延（#17，M2）：在监听器里返回
    /// [`AsyncReply::Pending`] 之后，用本次回调的 [`CallbackInput::dispatch_id`]
    /// 把返回值送回来。
    ///
    /// `value` = 这次回调的返回值本身（与同步路径 `{"ret": …}` 的内层同物）。
    /// 每次挂起**恰好结算一次**：重复结算是一条可读错误，绝不静默覆盖。
    pub fn fulfill(&self, dispatch_id: u64, value: Json) -> PluginResult {
        let api = self
            .fulfill_fn()
            .ok_or("宿主不支持 ctx_fulfill：请升级宿主")?;
        let payload = value.to_string();
        let res = self
            .invoke(|out| unsafe {
                api(self.handle, dispatch_id, Blob::new(payload.as_bytes()), out)
            })
            .map(|_| ());
        if res.is_ok() {
            registry().forget_cancel(self.owner, dispatch_id);
        }
        res
    }

    /// 为一次在飞的入站派发（[`Ctx::provide_iface_async`] / [`Ctx::on_async`] 的 `dispatch_id`）
    /// 注册协作取消回调（对应宿主 `OP_CANCEL`）。
    ///
    /// - 建议在返回 [`AsyncReply::Pending`] **之前**登记；
    /// - 回调为一次性：调用方取消 / 丢弃 Future 或 Stream / 超时 / `ctx.abort` 时触发恰好一次；
    /// - 正常通过 [`Ctx::fulfill`] / [`Ctx::stream_close`] / [`Ctx::stream_fail`] /
    ///   [`Ctx::stream_fail_payload`] 收尾或实例收到 `OP_DISPOSE` 时自动清理，不泄漏闭包。
    pub fn on_cancel<F>(&self, dispatch_id: u64, on_cancel: F) -> PluginResult
    where
        F: FnOnce(crate::ErrorPayload) + Send + 'static,
    {
        if dispatch_id == 0 {
            return Err("on_cancel 需要非零的 dispatch_id".to_string());
        }
        registry().register_cancel(self.owner, dispatch_id, Box::new(on_cancel));
        Ok(())
    }

    /// 往**这次派发对应的流**里推一块（#20，ADR 0001 §5）。
    ///
    /// `dispatch_id` 来自 [`Ctx::provide_iface_async`] 的方法体（第三个参数）或
    /// [`Ctx::on_async`] 的监听器（第二个参数）——同步的 `provide_iface` / `on`
    /// 拿不到它，因此**提供流的能力要求异步形态的方法体**。
    ///
    /// 窗口满时返回 [`StreamPush::Pending`]：**块没有被接受**，提供者要等
    /// `on_credit` 里给出的额度再重推这一块（额度一次一个位置）。
    /// 返回其它结局时 `on_credit` 不被使用——登记的那条回调会被撤销，不会漏。
    ///
    /// 同一次派发最多挂 N 条等待推送（N 是宿主侧的上限，由宿主决定、超过即拒绝）：
    /// 超出时**立即 `Err`**，这一块既不会进流，也不会进等待集合——换一个新的
    /// `on_credit` id 重推并不能绕过它。
    pub fn stream_push<F>(
        &self,
        dispatch_id: u64,
        chunk: Json,
        on_credit: F,
    ) -> Result<StreamPush, String>
    where
        F: FnOnce(StreamCredit) + Send + 'static,
    {
        let api = self
            .stream_push_fn()
            .ok_or("宿主不支持 ctx_stream_push：请升级宿主（流式是 ABI v2 的尾追加字段）")?;
        let continuation = registry().register_text_continuation_for(
            self.owner,
            Box::new(move |result| match result {
                Ok(payload) => {
                    let window = payload.get("window").and_then(Json::as_u64).unwrap_or(0) as usize;
                    on_credit(StreamCredit::Window(window));
                }
                // 宿主驳回（`args:[{"error": …}]`）：这条流已经不在了。
                Err(_) => on_credit(StreamCredit::Gone),
            }),
        );
        let payload = chunk.to_string();
        let (status, _) = self
            .invoke_statused(|out| unsafe {
                api(
                    self.handle,
                    dispatch_id,
                    Blob::new(payload.as_bytes()),
                    continuation,
                    out,
                )
            })
            .inspect_err(|_| {
                registry().forget(continuation);
            })?;
        match status {
            STATUS_OK => {
                registry().forget(continuation);
                Ok(StreamPush::Sent)
            }
            STATUS_PENDING => Ok(StreamPush::Pending),
            STATUS_STREAM_GONE => {
                registry().forget(continuation);
                Ok(StreamPush::Gone)
            }
            other => {
                registry().forget(continuation);
                Err(format!("ctx_stream_push 返回了意料之外的状态码 {other}"))
            }
        }
    }

    /// 正常收尾这条流（#21）：消费者读完已缓冲的块之后拿到 `Ok(None)`。
    ///
    /// **幂等**：流已经收场（或消费者已经离场）时同样返回 `Ok(())`——
    /// 提供者不需要先问一句"还在不在"。
    pub fn stream_close(&self, dispatch_id: u64) -> PluginResult {
        let api = self
            .stream_close_fn()
            .ok_or("宿主不支持 ctx_stream_close：请升级宿主")?;
        let res =
            match self.invoke_statused_safe(|out| unsafe { api(self.handle, dispatch_id, out) }) {
                Ok((STATUS_OK, _)) | Ok((STATUS_STREAM_GONE, _)) => Ok(()),
                Ok((other, _)) => Err(format!("ctx_stream_close 返回了意料之外的状态码 {other}")),
                Err(message) => Err(message),
            };
        if res.is_ok() {
            registry().forget_cancel(self.owner, dispatch_id);
        }
        res
    }

    /// 失败收尾这条流（#22）：消费者**立刻**读到 `reason`（缓冲丢弃）。
    ///
    /// 与 [`Ctx::stream_close`] 同样幂等。
    pub fn stream_fail(&self, dispatch_id: u64, reason: &str) -> PluginResult {
        let api = self
            .stream_fail_fn()
            .ok_or("宿主不支持 ctx_stream_fail：请升级宿主")?;
        let res = match self.invoke_statused_safe(|out| unsafe {
            api(self.handle, dispatch_id, Blob::new(reason.as_bytes()), out)
        }) {
            Ok((STATUS_OK, _)) | Ok((STATUS_STREAM_GONE, _)) => Ok(()),
            Ok((other, _)) => Err(format!("ctx_stream_fail 返回了意料之外的状态码 {other}")),
            Err(message) => Err(message),
        };
        if res.is_ok() {
            registry().forget_cancel(self.owner, dispatch_id);
        }
        res
    }

    /// 失败收尾这条流（#23，结构化错误载荷）：消费者**立刻**收到错误（缓冲丢弃）。
    ///
    /// 仅当宿主显式提供尾追加入口 [`HostApi::ctx_stream_fail_payload`] 时才传输完整
    /// [`crate::ErrorPayload`] JSON（保留 `code`/`category`/`certainty`/`retry`/`detail`）；
    /// 不提供该字段的旧宿主（包括仅声明 `ERROR_FORMAT_V1` 的 `0.1.5` 宿主）自动降级为
    /// [`Ctx::stream_fail`] 纯文本 `payload.error`。与 [`Ctx::stream_fail`] 同样幂等。
    pub fn stream_fail_payload(
        &self,
        dispatch_id: u64,
        payload: &crate::ErrorPayload,
    ) -> PluginResult {
        if let Some(api) = self.stream_fail_payload_fn() {
            let wire = payload.to_json();
            let res = match self.invoke_statused_safe(|out| unsafe {
                api(self.handle, dispatch_id, Blob::new(wire.as_bytes()), out)
            }) {
                Ok((STATUS_OK, _)) | Ok((STATUS_STREAM_GONE, _)) => Ok(()),
                Ok((other, _)) => Err(format!(
                    "ctx_stream_fail_payload 返回了意料之外的状态码 {other}"
                )),
                Err(message) => Err(message),
            };
            if res.is_ok() {
                registry().forget_cancel(self.owner, dispatch_id);
            }
            res
        } else {
            self.stream_fail(dispatch_id, &payload.error)
        }
    }

    /// 续跑 waterfall 的**剩余链**（#18，M2b）：在 `mode:"waterfall"` 的回调**内部**调用。
    ///
    /// 语义与 JS `await next(args)` 对应：`args` **替换**下游实参；下游完成后
    /// `on_done` 收到结果（`Ok(下游值)` / `Err(可读消息)`），随后用
    /// [`Ctx::fulfill`] 把**终值**送回派发方。宿主保证 `on_done` 恰好被调用一次
    /// （剩余链同步完成时就地调用，否则交给运行时）。
    pub fn next<F>(&self, dispatch_id: u64, args: Vec<Json>, on_done: F) -> PluginResult
    where
        F: FnOnce(Result<Json, String>) + Send + 'static,
    {
        let api = self.next_fn().ok_or("宿主不支持 ctx_next：请升级宿主")?;
        let cb = registry().register_text_continuation_for(self.owner, Box::new(on_done));
        let payload = serde_json::json!({ "args": args }).to_string();
        match self.invoke(|out| unsafe {
            api(
                self.handle,
                dispatch_id,
                Blob::new(payload.as_bytes()),
                cb,
                out,
            )
        }) {
            Ok(_) => Ok(()),
            Err(err) => {
                registry().forget(cb);
                Err(err)
            }
        }
    }

    /// [`Ctx::next`] 的详细版本：`on_done` 收到完整 `ErrorPayload`（旧字符串面保持
    /// 在 [`Ctx::next`]）。宿主必须带结构化兄弟字段；缺失时按 `unknown` 处理。
    #[allow(clippy::result_large_err)]
    pub fn next_detailed<F>(&self, dispatch_id: u64, args: Vec<Json>, on_done: F) -> PluginResult
    where
        F: FnOnce(Result<Json, crate::ErrorPayload>) + Send + 'static,
    {
        let api = self.next_fn().ok_or("宿主不支持 ctx_next：请升级宿主")?;
        let cb = registry().register_detailed_continuation_for(self.owner, Box::new(on_done));
        let payload = serde_json::json!({ "args": args }).to_string();
        match self.invoke(|out| unsafe {
            api(
                self.handle,
                dispatch_id,
                Blob::new(payload.as_bytes()),
                cb,
                out,
            )
        }) {
            Ok(_) => Ok(()),
            Err(err) => {
                registry().forget(cb);
                Err(err)
            }
        }
    }

    /// 取消一次在飞派发（#19，M2c）：该派发**及其后代**的挂起续延全部以「已取消」结算。
    ///
    /// `dispatch_id` 来自 [`CallbackInput::dispatch_id`]（取消自己正在处理的那次派发）
    /// 或 [`Ctx::dispatch_abortable`]（取消自己发起的那次派发）。
    pub fn abort(&self, dispatch_id: u64) -> PluginResult {
        let api = self.abort_fn().ok_or("宿主不支持 ctx_abort：请升级宿主")?;
        self.invoke(|out| unsafe { api(self.handle, dispatch_id, out) })
            .map(|_| ())
    }

    /// 用一份宿主函数表 + 实例句柄构造上下文（M2b）。
    ///
    /// 给**进程内的宿主/夹具/spike** 用：真实插件从入口拿到 `Ctx`（`apply` 的入参），
    /// 而"不经动态库的 ABI 形状插件"（`apply_via` + 手写 `CallFn`）需要一个构造点。
    /// 插件作者在真实插件里**不需要**它。
    pub fn from_host(host: &'static HostApi, handle: u64) -> Ctx {
        Ctx {
            host,
            handle,
            owner: handle,
        }
    }

    /// 注册一个纯数据服务。
    pub fn provide(&self, name: &str, value: Json) -> PluginResult {
        let api = self.provide_fn().ok_or("宿主不支持 ctx_provide")?;
        let payload = value.to_string();
        self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(name.as_bytes()),
                Blob::new(payload.as_bytes()),
                out,
            )
        })
        .map(|_| ())
    }

    /// 注册一个**带方法的服务**。
    ///
    /// `version` 是接口版本。**接口只能追加方法**：这样用 1 版编译的调用方
    /// 在 2 版的提供方上照常工作，而用 2 版编译的调用方在 1 版提供方上会拿到
    /// 一条明确的版本不匹配错误（宿主侧拒绝），而不是调用一个不存在的方法。
    pub fn provide_iface(
        &self,
        name: &str,
        version: u32,
        methods: Vec<(&'static str, IfaceFn)>,
    ) -> PluginResult {
        let api = self
            .provide_iface_fn()
            .ok_or("宿主不支持 ctx_provide_iface：请升级宿主，或改用 ctx.provide 暴露纯数据")?;
        let names: Vec<Json> = methods
            .iter()
            .map(|(name, _)| Json::String((*name).into()))
            .collect();
        let table: HashMap<String, IfaceFn> = methods
            .into_iter()
            .map(|(name, f)| (name.to_string(), f))
            .collect();

        // 一个接口只占一个回调 id：宿主把方法名带进来，这里做二次分派。
        // 于是跨 ABI 的调用是"（服务名, 方法名, JSON）"三元组，
        // 而不是函数指针表——**方法名成为契约，指针不是**。
        let dispatcher: Handler = Arc::new(move |input: CallbackInput| {
            let method = input.method.clone().unwrap_or_default();
            let Some(handler) = table.get(&method) else {
                return Err(format!(
                    "service \"{}\" 没有方法 \"{}\"；可用: {:?}",
                    input.event,
                    method,
                    table.keys().collect::<Vec<_>>()
                ));
            };
            handler(input.arg(), input.meta.clone())
        });
        let cb = registry().register_handler_for(self.owner, dispatcher);
        let names_json = serde_json::to_vec(&names).unwrap_or_else(|_| b"[]".to_vec());
        match self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(name.as_bytes()),
                version,
                Blob::new(&names_json),
                cb,
                out,
            )
        }) {
            Ok(_) => Ok(()),
            Err(err) => {
                registry().forget(cb);
                Err(err)
            }
        }
    }

    /// 注册一个**带方法的服务**，且方法体**可以挂起**（ADR 0001 §4）。
    ///
    /// 与 [`Ctx::provide_iface`] 逐条同构（同一个宿主 op、同一条线上形状：接口只占一个
    /// 回调 id、方法名是契约），区别只在方法体的形态。
    ///
    /// 下面这段是**真编译**的 doctest（只声明 `register_llm`、不调用：`Ctx` 只能由
    /// 宿主函数表构造；签名与 `apply` 里的用法逐字一致）：
    ///
    /// ```rust
    /// # fn main() {}
    /// use cordis_abi::sdk::{self, Ctx, Json};
    /// use std::sync::Arc;
    ///
    /// fn register_llm(ctx: &Ctx) -> Result<(), String> {
    ///     let generate: sdk::AsyncIfaceFn =
    ///         Arc::new(|_args: Json, _meta: Option<Json>, _dispatch_id: u64| {
    ///             // 记下 dispatch_id（比如塞进请求队列），稍后：
    ///             //   ctx.fulfill(dispatch_id, answer)
    ///             Ok(sdk::AsyncReply::Pending)
    ///         });
    ///     ctx.provide_iface_async("llm", 1, vec![("generate", generate)])
    /// }
    /// ```
    ///
    /// 于是 harness 的模型适配器 / 工具 / 会话日志都能写成**服务**（它们天然是异步的），
    /// 而不必为了挂起能力改写成事件监听器。返回 [`AsyncReply::Reply`] 就是"同步给答案"，
    /// 两条路径共用同一条通道，调用方不需要区分。
    pub fn provide_iface_async(
        &self,
        name: &str,
        version: u32,
        methods: Vec<(&'static str, AsyncIfaceFn)>,
    ) -> PluginResult {
        let api = self
            .provide_iface_fn()
            .ok_or("宿主不支持 ctx_provide_iface：请升级宿主，或改用 ctx.provide 暴露纯数据")?;
        let names: Vec<Json> = methods
            .iter()
            .map(|(name, _)| Json::String((*name).into()))
            .collect();
        let table: HashMap<String, AsyncIfaceFn> = methods
            .into_iter()
            .map(|(name, f)| (name.to_string(), f))
            .collect();
        let cb = registry().register_async_iface_for(self.owner, table);
        let names_json = serde_json::to_vec(&names).unwrap_or_else(|_| b"[]".to_vec());
        match self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(name.as_bytes()),
                version,
                Blob::new(&names_json),
                cb,
                out,
            )
        }) {
            Ok(_) => Ok(()),
            Err(err) => {
                registry().forget(cb);
                Err(err)
            }
        }
    }

    /// 调用另一个插件的服务方法。结果通过 `on_done` 返回。
    ///
    /// **宿主可能内联回调**（调用还没返回 `on_done` 就已经跑完了），
    /// 也可能稍后回调。调用方不需要区分这两种情况——这正是把
    /// "同步快速路径 + 异步兜底"藏在宿主里的好处。
    pub fn call_iface<F>(
        &self,
        service: &str,
        version: u32,
        method: &str,
        args: Json,
        on_done: F,
    ) -> PluginResult
    where
        F: FnOnce(Result<Json, String>) + Send + 'static,
    {
        let cb = registry().register_text_continuation_for(self.owner, Box::new(on_done));
        self.call_iface_with_cb(service, version, method, args, cb, false)
            .map(|_| ())
    }

    /// [`Ctx::call_iface`] 的详细版本：`on_done` 收到完整 `ErrorPayload`，旧字符串
    /// 面保持 [`Ctx::call_iface`]。宿主会在 `args[0]` 里同时保留 `error` 字符串与
    /// `code/category/certainty/retry/detail` 兄弟字段。
    #[allow(clippy::result_large_err)]
    pub fn call_iface_detailed<F>(
        &self,
        service: &str,
        version: u32,
        method: &str,
        args: Json,
        on_done: F,
    ) -> PluginResult
    where
        F: FnOnce(Result<Json, crate::ErrorPayload>) + Send + 'static,
    {
        let cb = registry().register_detailed_continuation_for(self.owner, Box::new(on_done));
        self.call_iface_with_cb(service, version, method, args, cb, false)
            .map(|_| ())
    }

    /// 可主动取消的 [`Ctx::call_iface`]：返回本次调用的 `dispatch_id`，配合 [`Ctx::abort`]
    /// 撤销在飞调用并向下游提供者传播取消（T1 `CallContext::cancel` / T2 `OP_CANCEL`）。
    pub fn call_iface_abortable<F>(
        &self,
        service: &str,
        version: u32,
        method: &str,
        args: Json,
        on_done: F,
    ) -> Result<u64, String>
    where
        F: FnOnce(Result<Json, String>) + Send + 'static,
    {
        let cb = registry().register_text_continuation_for(self.owner, Box::new(on_done));
        self.call_iface_with_cb(service, version, method, args, cb, true)?
            .ok_or_else(|| {
                "宿主没有返回 dispatch_id（它可能是更老版本的宿主）：`ctx.abort` 不可用".to_string()
            })
    }

    /// 可主动取消的 [`Ctx::call_iface_detailed`]：返回 `dispatch_id` 且回调接收结构化 [`crate::ErrorPayload`]。
    #[allow(clippy::result_large_err)]
    pub fn call_iface_detailed_abortable<F>(
        &self,
        service: &str,
        version: u32,
        method: &str,
        args: Json,
        on_done: F,
    ) -> Result<u64, String>
    where
        F: FnOnce(Result<Json, crate::ErrorPayload>) + Send + 'static,
    {
        let cb = registry().register_detailed_continuation_for(self.owner, Box::new(on_done));
        self.call_iface_with_cb(service, version, method, args, cb, true)?
            .ok_or_else(|| {
                "宿主没有返回 dispatch_id（它可能是更老版本的宿主）：`ctx.abort` 不可用".to_string()
            })
    }

    fn call_iface_with_cb(
        &self,
        service: &str,
        version: u32,
        method: &str,
        args: Json,
        cb: u64,
        require_id: bool,
    ) -> Result<Option<u64>, String> {
        let Some(api) = self.call_iface_fn() else {
            registry().forget(cb);
            return Err("宿主不支持 ctx_call_iface".into());
        };
        let payload = args.to_string();
        let response = match self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(service.as_bytes()),
                version,
                Blob::new(method.as_bytes()),
                Blob::new(payload.as_bytes()),
                cb,
                out,
            )
        }) {
            Ok(response) => response,
            Err(err) => {
                // 调用没起来：已经登记的续延必须撤销，否则永远等不到 on_done。
                registry().forget(cb);
                return Err(err);
            }
        };
        let parsed = serde_json::from_slice::<Json>(&response).ok();
        settle_inline(cb, &response);
        let id = parsed
            .as_ref()
            .and_then(|value| value.get("dispatch_id"))
            .and_then(Json::as_u64);
        if require_id && id.is_none() {
            return Err(
                "宿主没有返回 dispatch_id（它可能是更老版本的宿主）：`ctx.abort` 不可用"
                    .to_string(),
            );
        }
        Ok(id)
    }

    /// 派发一个有返回值的事件（`mode` 取 `"bail"` / `"serial"` / `"parallel"`）。
    /// 结果通过 `on_done` 返回，语义同 [`Ctx::call_iface`]。
    pub fn dispatch<F>(&self, event: &str, mode: &str, args: Vec<Json>, on_done: F) -> PluginResult
    where
        F: FnOnce(Result<Json, String>) + Send + 'static,
    {
        // 普通 dispatch 不要求 `dispatch_id`：v1 宿主没有这个字段，
        // 但派发本身仍然成功，不能把成功报成失败。
        self.dispatch_inner(event, mode, args, on_done, false)
            .map(|_| ())
    }

    /// 派发一个**可取消**的有返回值事件（M2c）：与 [`Ctx::dispatch`] 同义，
    /// 但把这次派发的 `dispatch_id` 还给调用方——[`Ctx::abort`] 用它撤销
    /// （连带撤销它的后代）。
    pub fn dispatch_abortable<F>(
        &self,
        event: &str,
        mode: &str,
        args: Vec<Json>,
        on_done: F,
    ) -> Result<u64, String>
    where
        F: FnOnce(Result<Json, String>) + Send + 'static,
    {
        self.dispatch_inner(event, mode, args, on_done, true)?
            .ok_or_else(|| {
                "宿主没有返回 dispatch_id（它是为更老的宿主编译的）：`ctx.abort` 不可用".to_string()
            })
    }

    fn dispatch_inner<F>(
        &self,
        event: &str,
        mode: &str,
        args: Vec<Json>,
        on_done: F,
        require_id: bool,
    ) -> Result<Option<u64>, String>
    where
        F: FnOnce(Result<Json, String>) + Send + 'static,
    {
        let api = self.dispatch_fn().ok_or("宿主不支持 ctx_dispatch")?;
        let cb = registry().register_text_continuation_for(self.owner, Box::new(on_done));
        let payload = serde_json::json!({ "mode": mode, "args": args }).to_string();
        let response = match self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(event.as_bytes()),
                Blob::new(payload.as_bytes()),
                cb,
                out,
            )
        }) {
            Ok(response) => response,
            Err(err) => {
                registry().forget(cb);
                return Err(err);
            }
        };
        let parsed: Json = match serde_json::from_slice::<Json>(&response) {
            Ok(parsed) if parsed.is_object() => parsed,
            Ok(_) => {
                registry().fail(cb, "宿主返回的内联响应不是 JSON 对象".to_string());
                return Err("宿主返回的内联响应不是 JSON 对象".to_string());
            }
            Err(err) => {
                // 派发已经发生；续延必须收到错误，不能只 `forget` 后让 `on_done`
                // 永远不调用。`settle_inline` 也是同一条失败路径。
                registry().fail(cb, format!("宿主返回的内联响应不是合法 JSON: {err}"));
                return Err(err.to_string());
            }
        };
        // 先结算内联回调，再判断 dispatch_id：v1 宿主没有 id，但派发已经成功。
        settle_inline(cb, &response);
        let id = parsed.get("dispatch_id").and_then(Json::as_u64);
        if require_id && id.is_none() {
            return Err(
                "宿主没有返回 dispatch_id（它是为更老宿主编译的）：`ctx.abort` 不可用".to_string(),
            );
        }
        Ok(id)
    }

    /// [`Ctx::dispatch`] 的详细版本：`on_done` 收到完整 `ErrorPayload`。
    /// 普通 dispatch 不要求 `dispatch_id`，与旧面一致。
    #[allow(clippy::result_large_err)]
    pub fn dispatch_detailed<F>(
        &self,
        event: &str,
        mode: &str,
        args: Vec<Json>,
        on_done: F,
    ) -> PluginResult
    where
        F: FnOnce(Result<Json, crate::ErrorPayload>) + Send + 'static,
    {
        self.dispatch_inner_detailed(event, mode, args, on_done, false)
            .map(|_| ())
    }

    fn dispatch_inner_detailed<F>(
        &self,
        event: &str,
        mode: &str,
        args: Vec<Json>,
        on_done: F,
        require_id: bool,
    ) -> Result<Option<u64>, String>
    where
        F: FnOnce(Result<Json, crate::ErrorPayload>) + Send + 'static,
    {
        let api = self.dispatch_fn().ok_or("宿主不支持 ctx_dispatch")?;
        let cb = registry().register_detailed_continuation_for(self.owner, Box::new(on_done));
        let payload = serde_json::json!({ "mode": mode, "args": args }).to_string();
        let response = match self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(event.as_bytes()),
                Blob::new(payload.as_bytes()),
                cb,
                out,
            )
        }) {
            Ok(response) => response,
            Err(err) => {
                registry().forget(cb);
                return Err(err);
            }
        };
        let parsed: Json = match serde_json::from_slice::<Json>(&response) {
            Ok(parsed) if parsed.is_object() => parsed,
            Ok(_) => {
                registry().fail(cb, "宿主返回的内联响应不是 JSON 对象".to_string());
                return Err("宿主返回的内联响应不是 JSON 对象".to_string());
            }
            Err(err) => {
                registry().fail(cb, format!("宿主返回的内联响应不是合法 JSON: {err}"));
                return Err(err.to_string());
            }
        };
        settle_inline(cb, &response);
        let id = parsed.get("dispatch_id").and_then(Json::as_u64);
        if require_id && id.is_none() {
            return Err(
                "宿主没有返回 dispatch_id（它是为更老宿主编译的）：`ctx.abort` 不可用".to_string(),
            );
        }
        Ok(id)
    }

    /// 注册事件监听器。监听器由宿主在派发时**同步**回调进来。
    pub fn on<F>(&self, event: &str, handler: F) -> PluginResult
    where
        F: Fn(Vec<Json>) -> Result<Json, String> + Send + Sync + 'static,
    {
        let api = self.on_fn().ok_or("宿主不支持 ctx_on")?;
        let dispatcher: Handler = Arc::new(move |input: CallbackInput| handler(input.args));
        let cb = registry().register_handler_for(self.owner, dispatcher);
        self.emit_raw(api, event, cb)
    }

    /// 注册一个**可以挂起**的事件监听器（M2，D3）。
    ///
    /// 与 [`Ctx::on`] 的唯一区别：监听器可以返回 [`AsyncReply::Pending`] 表示
    /// "结果稍后经 [`Ctx::fulfill`] 结算"——异步的存在感只跨越**这一次回调**。
    /// 宿主侧行为：同步返回 ⇒ 与 `on` 逐字相同；挂起 ⇒ 宿主 await 结算后再继续。
    pub fn on_async<F>(&self, event: &str, handler: F) -> PluginResult
    where
        F: Fn(Vec<Json>, u64) -> Result<AsyncReply, String> + Send + Sync + 'static,
    {
        let api = self.on_fn().ok_or("宿主不支持 ctx_on")?;
        let dispatcher: AsyncHandler = Arc::new(handler);
        let cb = registry().register_async_handler_for(self.owner, dispatcher);
        self.emit_raw(api, event, cb)
    }

    /// 只管发不管收（`emit` 在 cordis 里本来就不 await、不取返回值）。
    pub fn emit(&self, event: &str, args: Vec<Json>) -> PluginResult {
        let api = self.emit_fn().ok_or("宿主不支持 ctx_emit")?;
        let payload = serde_json::json!({ "mode": "emit", "args": args }).to_string();
        self.invoke(|out| unsafe {
            api(
                self.handle,
                Blob::new(event.as_bytes()),
                Blob::new(payload.as_bytes()),
                0,
                out,
            )
        })
        .map(|_| ())
    }

    /// 注册一个"卸载时回调"的清理动作。
    pub fn effect<F>(&self, cleanup: F) -> PluginResult
    where
        F: FnOnce() + Send + 'static,
    {
        let api = self.effect_fn().ok_or("宿主不支持 ctx_effect")?;
        let id = registry().register_cleanup_for(self.owner, Box::new(cleanup));
        match self.invoke(|out| unsafe { api(self.handle, id, out) }) {
            Ok(_) => Ok(()),
            Err(err) => {
                // 注册没落地 ⇒ 清理闭包永远不会被宿主调用，必须现在就撤销。
                registry().forget(id);
                Err(err)
            }
        }
    }

    pub fn log(&self, level: u32, message: &str) {
        if let Some(api) = self.log_fn() {
            unsafe {
                api(self.handle, level, Blob::new(message.as_bytes()));
            }
        }
    }

    fn emit_raw(&self, api: CtxOnFn, event: &str, cb: u64) -> PluginResult {
        match self.invoke(|out| unsafe { api(self.handle, Blob::new(event.as_bytes()), cb, out) }) {
            Ok(_) => Ok(()),
            Err(err) => {
                // 宿主拒绝注册（实例已卸载 / 已关闭）时，刚放进全局回调表的
                // 闭包必须一起撤销；否则失效实例再也不会收到 OP_DISPOSE，
                // 这些闭包捕获的对象就永远回收不了。
                registry().forget(cb);
                Err(err)
            }
        }
    }

    /// 所有宿主调用的统一通道：处理 `TooSmall` 重试与错误解码。
    ///
    /// 这是"全部内存归宿主所有"的红利——**跨边界零分配**，插件侧不需要任何
    /// ownership 记账，也不存在跨分配器释放的崩溃面。
    fn invoke<F>(&self, call: F) -> Result<Vec<u8>, String>
    where
        F: Fn(*mut Out) -> i32,
    {
        // 默认不重试：写操作已经在宿主侧执行，重放会重复副作用。
        self.invoke_with(Retry::Never, call)
    }

    /// 只读/幂等操作的调用通道：允许在 `STATUS_TOO_SMALL` 时扩容重试。
    fn invoke_read<F>(&self, call: F) -> Result<Vec<u8>, String>
    where
        F: Fn(*mut Out) -> i32,
    {
        self.invoke_with(Retry::Safe, call)
    }

    #[allow(clippy::result_large_err)]
    fn invoke_detail<F>(&self, call: F) -> Result<Vec<u8>, crate::ErrorPayload>
    where
        F: Fn(*mut Out) -> i32,
    {
        self.invoke_with_detail(Retry::Never, call)
    }

    #[allow(clippy::result_large_err)]
    fn invoke_read_detail<F>(&self, call: F) -> Result<Vec<u8>, crate::ErrorPayload>
    where
        F: Fn(*mut Out) -> i32,
    {
        self.invoke_with_detail(Retry::Safe, call)
    }

    fn invoke_with<F>(&self, retry: Retry, call: F) -> Result<Vec<u8>, String>
    where
        F: Fn(*mut Out) -> i32,
    {
        self.invoke_with_detail(retry, call)
            .map_err(|payload| payload.error)
    }

    /// 保留完整 `ErrorPayload` 的调用通道；旧 `invoke_with` 只是它的 `.error` 兼容边界。
    #[allow(clippy::result_large_err)]
    fn invoke_with_detail<F>(&self, retry: Retry, call: F) -> Result<Vec<u8>, crate::ErrorPayload>
    where
        F: Fn(*mut Out) -> i32,
    {
        // 16 KiB 起步，尽量让大返回值走正常路径；超过时写操作宁可报错也不重放。
        let mut cap = 16 * 1024usize;
        for _ in 0..8 {
            let mut buffer = match response_buffer(cap) {
                Ok(buffer) => buffer,
                Err(message) => return Err(protocol_error(message, "host_too_small")),
            };
            let mut out = Out {
                ptr: buffer.as_mut_ptr(),
                cap,
                len: 0,
            };
            let status = call(&mut out);
            match status {
                STATUS_OK => {
                    truncate_checked(&mut buffer, out.len, cap)?;
                    return Ok(buffer);
                }
                STATUS_TOO_SMALL => {
                    if retry == Retry::Never {
                        return Err(protocol_error(
                            format!(
                                "宿主响应需要 {} 字节，超过初始缓冲 {cap}；该操作不可重试（重放会重复执行副作用）",
                                out.len
                            ),
                            "host_too_small",
                        ));
                    }
                    cap = match retry_cap(out.len, cap) {
                        Ok(cap) => cap,
                        Err(message) => return Err(protocol_error(message, "host_too_small")),
                    };
                    continue;
                }
                STATUS_ERR => {
                    truncate_checked(&mut buffer, out.len, cap)?;
                    return Err(decode_host_error(self.host, &buffer));
                }
                STATUS_UNSUPPORTED => {
                    return Err(protocol_error(
                        "宿主不支持这个操作（版本过旧？）",
                        "host_unsupported",
                    ))
                }
                other => {
                    return Err(protocol_error(
                        format!("宿主返回了意料之外的状态码 {other}"),
                        "host_bad_status",
                    ))
                }
            }
        }
        Err(protocol_error(
            "响应在多次重试后仍然放不下",
            "host_bad_reply",
        ))
    }

    /// [`Ctx::invoke`] 的"状态码可判别"版本：`STATUS_OK` / `STATUS_PENDING` /
    /// `STATUS_STREAM_GONE` 这些**不是错误**的结局原样交给调用方决定，
    /// 只有 `STATUS_ERR` 与 `STATUS_UNSUPPORTED` 变成可读错误。
    ///
    /// 为什么需要它：流式推送的"窗口满了"是一个**正常结局**，把它压成错误
    /// 会让插件无法区分"没推成但流还活着"与"流没了"（两者要采取不同动作）。
    fn invoke_statused<F>(&self, call: F) -> Result<(i32, Vec<u8>), String>
    where
        F: Fn(*mut Out) -> i32,
    {
        self.invoke_statused_with(Retry::Never, call)
    }

    /// 幂等状态码通道（`stream_close`/`stream_fail`）：允许扩容重试。
    fn invoke_statused_safe<F>(&self, call: F) -> Result<(i32, Vec<u8>), String>
    where
        F: Fn(*mut Out) -> i32,
    {
        self.invoke_statused_with(Retry::Safe, call)
    }

    fn invoke_statused_with<F>(&self, retry: Retry, call: F) -> Result<(i32, Vec<u8>), String>
    where
        F: Fn(*mut Out) -> i32,
    {
        let mut cap = 16 * 1024usize;
        for _ in 0..8 {
            let mut buffer = response_buffer(cap)?;
            let mut out = Out {
                ptr: buffer.as_mut_ptr(),
                cap,
                len: 0,
            };
            let status = call(&mut out);
            match status {
                STATUS_TOO_SMALL => {
                    if retry == Retry::Never {
                        return Err(format!(
                            "宿主响应需要 {} 字节，超过初始缓冲 {cap}；该操作不可重试（重放会重复执行副作用）",
                            out.len
                        ));
                    }
                    cap = retry_cap(out.len, cap)?;
                    continue;
                }
                STATUS_ERR => {
                    truncate_checked(&mut buffer, out.len, cap).map_err(|err| err.error)?;
                    return Err(decode_host_error(self.host, &buffer).error);
                }
                STATUS_UNSUPPORTED => return Err("宿主不支持这个操作（版本过旧？）".into()),
                other => {
                    truncate_checked(&mut buffer, out.len, cap).map_err(|err| err.error)?;
                    return Ok((other, buffer));
                }
            }
        }
        Err("响应在多次重试后仍然放不下".into())
    }
}

#[allow(clippy::result_large_err)]
fn truncate_checked(
    buffer: &mut Vec<u8>,
    len: usize,
    cap: usize,
) -> Result<(), crate::ErrorPayload> {
    if len > buffer.len() {
        return Err(protocol_error(
            format!("宿主响应声称 {len} 字节，超过插件缓冲 {cap} 字节；消息未完整写入"),
            "host_protocol",
        ));
    }
    buffer.truncate(len);
    Ok(())
}

/// 从宿主的 `{"handle": <u64>}` 响应里解出派生句柄。宿主侧的布局
/// （bit63=1）是宿主的实现细节，插件侧只把它当**不透明 u64** 记账。
fn parse_handle(raw: &[u8], op: &str) -> Result<u64, String> {
    let parsed: Json = serde_json::from_slice(raw).map_err(|err| err.to_string())?;
    parsed
        .get("handle")
        .and_then(Json::as_u64)
        .ok_or_else(|| format!("{op} 的宿主响应里没有 handle 字段"))
}

/// 宿主函数表的**自有副本**（copy-on-attach，G15）。一个 cdylib 一份（即"一个插件一份"）。
static HOST: OnceLock<HostApi> = OnceLock::new();
static APPLY: OnceLock<&'static ApplyFn> = OnceLock::new();

/// 扩展静态能力清单（`OP_CAPABILITIES`，句柄 0 预挂载可读）：可选依赖与诊断版本。
#[derive(Default, Clone)]
struct StaticCapabilities {
    optional_inject: Vec<String>,
    version: Option<String>,
}

static STATIC_CAPABILITIES: OnceLock<Mutex<StaticCapabilities>> = OnceLock::new();

fn static_capabilities() -> &'static Mutex<StaticCapabilities> {
    STATIC_CAPABILITIES.get_or_init(|| Mutex::new(StaticCapabilities::default()))
}
// ------------------------------------------------------------------ 装配

#[derive(Copy, Clone)]
struct SyncDescPtr(*const PluginDesc);

// SAFETY: `PluginDesc` is immutable process-lifetime metadata leaked via `Box::leak`
// (or null on init panic) and safely shared across threads.
unsafe impl Send for SyncDescPtr {}
unsafe impl Sync for SyncDescPtr {}

pub struct DescSlot {
    slot: OnceLock<SyncDescPtr>,
}

impl DescSlot {
    pub const fn new() -> Self {
        Self {
            slot: OnceLock::new(),
        }
    }

    pub fn get_or_init(&self, build: impl FnOnce() -> *const PluginDesc) -> *const PluginDesc {
        self.slot.get_or_init(|| SyncDescPtr(build())).0
    }

    /// 与 [`DescSlot::get_or_init`] 相同，但把构造期的 panic 截在入口内。
    ///
    /// `cordis_plugin_v1` 是 `extern "C"`；从 Rust 1.81 起，panic 越过 C ABI
    /// 边界会直接 abort。非法 schema 是插件作者的声明错误，应该让宿主得到
    /// “描述表为空”的可读装载错误，而不是把整个宿主进程带走。
    pub fn get_or_init_catching(
        &self,
        build: impl FnOnce() -> *const PluginDesc,
    ) -> *const PluginDesc {
        self.slot
            .get_or_init(
                || match std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)) {
                    Ok(desc) => SyncDescPtr(desc),
                    Err(payload) => {
                        eprintln!(
                            "[cordis] 插件描述表构造失败: {}",
                            panic_message(payload.as_ref())
                        );
                        SyncDescPtr(std::ptr::null())
                    }
                },
            )
            .0
    }
}

impl Default for DescSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// 构造插件描述表。由 `cordis_plugin!` 宏调用，通常不需要手写。
pub fn build_plugin<A>(name: &str, inject: &[&str], apply: A) -> *const PluginDesc
where
    A: Fn(&Ctx, Json) -> PluginResult + Send + Sync + 'static,
{
    build_plugin_with_volatile(name, inject, &[], apply)
}

/// 构造**带 volatile 声明**的插件描述表（M4-5）。
///
/// `volatile` 里的点号路径就是"配置只差它们时不要重挂"的那些位置；
/// 插件用 [`volatile`] 读当前值。声明是静态能力，所以走编译期参数而不是运行期注册。
pub fn build_plugin_with_volatile<A>(
    name: &str,
    inject: &[&str],
    volatile: &[&'static str],
    apply: A,
) -> *const PluginDesc
where
    A: Fn(&Ctx, Json) -> PluginResult + Send + Sync + 'static,
{
    build_plugin_with_provision(name, inject, volatile, &[], apply)
}

/// 构造**带 volatile 与 provision 声明**的插件描述表（M5）。
///
/// `provision` 是"我能安装哪些 key"的声明，写进 `PluginDesc` 的**尾字段**：
/// 宿主在挂载之前就能读到它（`Capabilities`/`probe_capabilities`/`inspect`），
/// v1 宿主根本不看这个字段（它们只读冻结前缀）。命名空间与 `impls_owned_by` 同一口径
/// （支持裸名或 `<name>@<major>`）。
///
/// # 一个进程只该有一个（重要）
/// 这是"**不经动态库**造一个 ABI 形状插件"的装配入口（宿主夹具、spike、示例用）。
/// 它的 `apply` 槽是**进程级**的：同一进程里第二次调用本函数会用新描述表覆盖入口，
/// 但 apply 槽只认第一个安装的闭包（真插件走 [`cordis_plugin!`]，每个宏调用生成
/// 自己的入口函数，**不受这条限制**）。所以一次进程里只造一个；要造多个，请用
/// `cordis_plugin!`（或把它们放进各自的动态库）。
pub fn build_plugin_with_schema<A>(
    name: &str,
    inject: &[&str],
    volatile: &[&'static str],
    provision: &[&str],
    schema: Option<&str>,
    apply: A,
) -> *const PluginDesc
where
    A: Fn(&Ctx, Json) -> PluginResult + Send + Sync + 'static,
{
    build_plugin_with_capabilities(name, inject, &[], volatile, provision, schema, None, apply)
}

/// 构造完整静态能力声明的插件描述表：同时写入 `optional_inject` 与诊断 `version`
/// （通过 `OP_CAPABILITIES` 暴露给宿主预挂载审阅，不改 `PluginDesc` 布局）。
#[allow(clippy::too_many_arguments)]
pub fn build_plugin_with_capabilities<A>(
    name: &str,
    inject: &[&str],
    optional_inject: &[&str],
    volatile: &[&'static str],
    provision: &[&str],
    schema: Option<&str>,
    version: Option<&str>,
    apply: A,
) -> *const PluginDesc
where
    A: Fn(&Ctx, Json) -> PluginResult + Send + Sync + 'static,
{
    let schema_json: Option<&'static [u8]> = match schema {
        Some(text) => {
            assert!(
                text.len() <= crate::MAX_CONFIG_SCHEMA_BYTES,
                "插件 schema 超过 {} 字节上限",
                crate::MAX_CONFIG_SCHEMA_BYTES
            );
            let value: Json = serde_json::from_str(text).expect("插件 schema 必须是合法 JSON");
            assert!(
                value.is_object(),
                "插件 schema 必须是 JSON 对象（当前是 {}）",
                value
            );
            Some(Box::leak(text.as_bytes().to_vec().into_boxed_slice()))
        }
        None => None,
    };
    // 描述表与其内容是 `'static`：`Box::leak` 一次，进程内只发生一次。
    let id: &'static [u8] = Box::leak(name.as_bytes().to_vec().into_boxed_slice());
    let inject_list: Vec<Json> = inject.iter().map(|s| Json::String((*s).into())).collect();
    let inject_json: &'static [u8] =
        Box::leak(serde_json::to_vec(&inject_list).unwrap().into_boxed_slice());
    let provision_list: Vec<Json> = provision
        .iter()
        .map(|s| Json::String((*s).into()))
        .collect();
    let provision_json: &'static [u8] = Box::leak(
        serde_json::to_vec(&provision_list)
            .unwrap()
            .into_boxed_slice(),
    );
    let boxed: Box<ApplyFn> = Box::new(apply);
    let apply: &'static ApplyFn = Box::leak(boxed);
    let _ = APPLY.set(apply);
    // 声明的路径表也要 `'static`（与 id/inject 同样的 `Box::leak` 处理）。
    let volatile: &'static [&'static str] = Box::leak(volatile.to_vec().into_boxed_slice());
    set_volatile_paths(volatile);
    {
        let mut caps = static_capabilities()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        caps.optional_inject = optional_inject.iter().map(|s| (*s).to_string()).collect();
        caps.version = version.map(str::to_string);
    }

    let desc: &'static PluginDesc = Box::leak(Box::new(PluginDesc {
        abi_version: crate::ABI_VERSION,
        size: std::mem::size_of::<PluginDesc>() as u32,
        id: Blob {
            ptr: id.as_ptr(),
            len: id.len(),
        },
        inject: Blob {
            ptr: inject_json.as_ptr(),
            len: inject_json.len(),
        },
        schema: schema_json.map_or(crate::Blob::EMPTY, crate::Blob::new),
        attach,
        call,
        provision: Blob {
            ptr: provision_json.as_ptr(),
            len: provision_json.len(),
        },
        error_format: crate::ERROR_FORMAT_V1,
        tail_reserved: 0,
    }));
    desc
}

/// 旧公开构造器：不带 schema，保持既有调用方源码兼容。
pub fn build_plugin_with_provision<A>(
    name: &str,
    inject: &[&str],
    volatile: &[&'static str],
    provision: &[&str],
    apply: A,
) -> *const PluginDesc
where
    A: Fn(&Ctx, Json) -> PluginResult + Send + Sync + 'static,
{
    build_plugin_with_schema(name, inject, volatile, provision, None, apply)
}

/// 登记**宿主函数表**（copy-on-attach，G15）：按 `host.size` 拷进插件自有的
/// 零初始化缓冲，此后插件的一切读都走这份副本。
///
/// `pub` 只是测试 seam（D8）；插件正常经由 `PluginDesc.attach` 间接触达它。
///
/// # Safety
///
/// `host` 必须指向一个按 [`HostApi`] 布局起始、且至少可读 `size` 字节的宿主函数表；
/// 可以为空指针（此时直接返回）。
pub unsafe extern "C" fn attach(host: *const HostApi) {
    if host.is_null() {
        return;
    }
    // 版本闸门就在这里，而不是在每次 call 里：一次检查，之后零成本。
    // 主版本不等就不予登记，后续 call 返回"版本不匹配"，宿主会把它标成 FAILED
    // ——失败是**显式**的，而不是以未定义行为的形式出现。
    // 按字节读前 8 字节（`abi_version` + `size`），避免未对齐指针在 copy-on-attach 前触发 UB。
    let mut header = [0u32; 2];
    unsafe {
        std::ptr::copy_nonoverlapping(
            host as *const u8,
            header.as_mut_ptr() as *mut u8,
            std::mem::size_of::<[u32; 2]>(),
        );
    }
    let abi_version = header[0];
    let host_size = header[1] as usize;
    if abi_version != crate::ABI_VERSION || host_size < 8 {
        return;
    }
    // copy-on-attach（G15）：宿主表可能比本插件认识的布局**短**（旧宿主只分配
    // `size` 字节），所以只拷 `min(host.size, sizeof::<HostApi>())` 进零初始化的
    // 自有副本——`size` 之外的字段保持零（`Option<fn>` 的零表示就是 `None`，
    // 正是"宿主不支持"的语义）。此后一切读都在副本之内，越界读无从发生。
    //
    // SAFETY：`HostApi::default()` 只含 u32 与 `Option<fn>`，是合法的全零语义；
    // `copy_nonoverlapping` 只读宿主表前 `min(size, sizeof)` 字节（`size` 由宿主
    // 声明，必在其分配之内），目的端是本进程自有的栈上副本，两者不重叠。
    let copy: HostApi = unsafe {
        let mut copy = HostApi::default();
        let bytes = host_size.min(std::mem::size_of::<HostApi>());
        std::ptr::copy_nonoverlapping(
            host as *const u8,
            &mut copy as *mut HostApi as *mut u8,
            bytes,
        );
        // 副本只真正拥有 `bytes` 字节；把声明尺寸收回到实际拷贝量，
        // 后续 `field_at` 的边界才与这块内存的真实尺寸一致。
        copy.size = bytes as u32;
        copy
    };
    let _ = HOST.set(copy);
}

/// 测试 seam（D8）：`attach` 登记的那份宿主表副本（未登记 / 版本不符 ⇒ `None`）。
///
/// 宿主侧读它只是为了断言插件登记了什么；插件代码不该用它。
pub fn attached_host() -> Option<&'static HostApi> {
    HOST.get()
}

unsafe extern "C" fn call(ctx: u64, op: u32, a: Blob, b: Blob, out: *mut Out) -> i32 {
    if out.is_null() {
        return STATUS_ERR;
    }
    let target = &mut *out;
    let Some(host) = HOST.get() else {
        return write_error(
            target,
            0,
            "plugin abi_version mismatch: rebuild this plugin against cordis-abi v1",
            "abi_mismatch",
            "lifecycle",
        );
    };
    let _ = b;
    // **M5-1 护栏**：下面跑的是插件的**用户代码**（apply / 监听器 / cleanup），
    // 而 `call` 是 `extern "C"` 边界——"C" ABI 不可展开，panic 一旦试图跨过它，
    // 进程直接 abort（宿主连一条可读诊断都拿不到）。`catch_unwind` 放在这里，
    // panic 就在边界**之内**被截住：插件侧的表现是"这次调用失败了"。
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        dispatch(host, ctx, op, a, target)
    })) {
        Ok(status) => {
            // 初始化失败（含 panic）时宿主不会给这个实例发 OP_DISPOSE（它从未成功
            // apply 过），但 apply 里已经注册的事件/接口/续延回调必须在这里回收；
            // 已登记的 `ctx.effect` 清理闭包保留给宿主 `Fiber::fail` 经 `OP_CLEANUP` 按 LIFO 真正执行。
            // 回收过程会运行用户闭包的 Drop，必须同样包在 catch_unwind 内，防止跨 extern "C" abort。
            if op == OP_APPLY && status != STATUS_OK {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if registry().dispose_owner_on_apply_failure(ctx) {
                        forget_volatile(ctx);
                    }
                }));
            }
            status
        }
        Err(payload) => {
            if op == OP_APPLY {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if registry().dispose_owner_on_apply_failure(ctx) {
                        forget_volatile(ctx);
                    }
                }));
            }
            let message = format!(
                "插件在 {} 中 panic: {}",
                phase_of(op),
                panic_message(&*payload)
            );
            write_error(target, host.error_format(), &message, "panic", "lifecycle")
        }
    }
}

/// 写一条 `STATUS_ERR`。双方能力都支持时写结构化载荷；结构化放不下就退回纯文本，
/// **至少保留人类可读消息**（ADR 0004 §4.5）。
///
/// # Safety
/// `target` 必须指向宿主提供的有效输出缓冲。
unsafe fn write_error(
    target: &mut Out,
    error_format: u32,
    message: &str,
    code: &str,
    category: &str,
) -> i32 {
    if error_format >= crate::ERROR_FORMAT_V1 {
        let payload = crate::ErrorPayload::new(message)
            .with_code(code)
            .with_category(category)
            .to_json();
        if target.write(payload.as_bytes()) == STATUS_OK {
            return STATUS_ERR;
        }
    }
    target.write(truncate_utf8(message, target.cap).as_bytes());
    STATUS_ERR
}

/// 截到 `max` 字节以内，且不切断 UTF-8 字符边界；有空间时带 `…` 截断标记。
fn truncate_utf8(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    const MARKER: &str = "…";
    if max <= MARKER.len() {
        return if max >= MARKER.len() {
            MARKER.to_string()
        } else {
            String::new()
        };
    }
    let mut end = max - MARKER.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&text[..end]);
    out.push_str(MARKER);
    out
}

/// 宿主→插件：只有宿主声明了能力位时才尝试解析；解析失败保留原文。
/// 旧宿主或无法解析的文本按 `unknown` 处理，绝不解释成成功。
/// 旧字符串 API 只取 `.error`。
fn decode_host_error(host: &HostApi, bytes: &[u8]) -> crate::ErrorPayload {
    let text = String::from_utf8_lossy(bytes);
    if host.error_format() >= crate::ERROR_FORMAT_V1 {
        if let Some(payload) = crate::ErrorPayload::from_json(&text) {
            return payload;
        }
    }
    crate::ErrorPayload::new(text.into_owned())
}

fn protocol_error(message: impl Into<String>, code: &str) -> crate::ErrorPayload {
    crate::ErrorPayload::new(message)
        .with_code(code)
        .with_category("protocol")
}

/// 一次 op 的分派（`call` 的实体）。
///
/// 单独抽出来只是为了让上面那个 `catch_unwind` 能**包住整段用户代码**：
/// 面板在哪里，护栏就画在哪里。
///
/// # Safety
/// 与 [`call`] 相同的契约：`target` 必须指向宿主提供的有效输出缓冲。
unsafe fn dispatch(host: &'static HostApi, ctx: u64, op: u32, a: Blob, target: &mut Out) -> i32 {
    match op {
        OP_PING => target.write(format!("ok:{}", crate::ABI_VERSION).as_bytes()),
        OP_VOLATILE_PATHS => {
            let paths: Vec<&str> = volatile_paths().to_vec();
            target.write(serde_json::json!({ "ret": paths }).to_string().as_bytes())
        }
        OP_CAPABILITIES => {
            let caps = static_capabilities()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let mut body = serde_json::Map::new();
            body.insert(
                "optionalInject".to_string(),
                serde_json::json!(caps.optional_inject),
            );
            if let Some(version) = caps.version {
                body.insert("version".to_string(), serde_json::json!(version));
            }
            target.write(
                serde_json::json!({ "ret": Json::Object(body) })
                    .to_string()
                    .as_bytes(),
            )
        }
        OP_VOLATILE_APPLY => {
            let bytes = match a.try_as_bytes() {
                Ok(bytes) => bytes,
                Err(reason) => {
                    return write_error(
                        target,
                        host.error_format(),
                        &format!("OP_VOLATILE_APPLY 载荷非法: {reason}"),
                        "bad_payload",
                        "protocol",
                    );
                }
            };
            let payload: Json = serde_json::from_slice(bytes).unwrap_or(Json::Null);
            match apply_volatile(ctx, &payload) {
                Ok(()) => target.write(b""),
                Err(message) => write_error(
                    target,
                    host.error_format(),
                    &message,
                    "volatile_apply",
                    "business",
                ),
            }
        }
        OP_APPLY => {
            let bytes = match a.try_as_bytes() {
                Ok(bytes) => bytes,
                Err(reason) => {
                    return write_error(
                        target,
                        host.error_format(),
                        &format!("OP_APPLY 载荷非法: {reason}"),
                        "bad_payload",
                        "protocol",
                    );
                }
            };
            let config: Json = if bytes.is_empty() {
                Json::Null
            } else {
                match serde_json::from_slice(bytes) {
                    Ok(value) => value,
                    Err(err) => {
                        return write_error(
                            target,
                            host.error_format(),
                            &format!("OP_APPLY 载荷不是合法 JSON: {err}"),
                            "bad_payload",
                            "protocol",
                        );
                    }
                }
            };
            let ctx = Ctx {
                host,
                handle: ctx,
                owner: ctx,
            };
            let Some(apply) = APPLY.get() else {
                return write_error(
                    target,
                    host.error_format(),
                    "plugin was not initialized",
                    "not_initialized",
                    "lifecycle",
                );
            };
            // 先播种这个实例的 volatile 副本再跑 apply：插件在 apply 里就能读到值。
            let _owner = VolatileOwner::enter(Some(ctx.handle));
            seed_volatile(ctx.handle, &config);
            match apply(&ctx, config) {
                Ok(()) => target.write(b""),
                Err(message) => write_error(
                    target,
                    host.error_format(),
                    &message,
                    "apply_failed",
                    "business",
                ),
            }
        }
        OP_DISPOSE => {
            // 只清这个实例的回调与 volatile 副本；同一 cdylib 的其它实例不受影响。
            registry().dispose_owner(ctx);
            forget_volatile(ctx);
            target.write(b"")
        }
        OP_CANCEL => {
            let bytes = match a.try_as_bytes() {
                Ok(bytes) => bytes,
                Err(reason) => {
                    return write_error(
                        target,
                        host.error_format(),
                        &format!("OP_CANCEL 载荷非法: {reason}"),
                        "bad_payload",
                        "protocol",
                    );
                }
            };
            let payload: Json = serde_json::from_slice(bytes).unwrap_or(Json::Null);
            let dispatch_id = payload
                .get("dispatch_id")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let reason = payload
                .get("reason")
                .and_then(Json::as_str)
                .unwrap_or("已取消：调用方撤销了这次派发");
            let code = payload
                .get("code")
                .and_then(Json::as_str)
                .unwrap_or("host_cancel");
            let category = payload
                .get("category")
                .and_then(Json::as_str)
                .unwrap_or("cancel");
            let certainty = payload
                .get("certainty")
                .and_then(Json::as_str)
                .unwrap_or("unknown");
            let error = crate::ErrorPayload::new(reason)
                .with_code(code)
                .with_category(category)
                .with_certainty(certainty);
            if dispatch_id != 0 {
                registry().fire_cancel(ctx, dispatch_id, error);
            }
            target.write(b"")
        }
        OP_CALLBACK => {
            let bytes = match a.try_as_bytes() {
                Ok(bytes) => bytes,
                Err(reason) => {
                    return write_error(
                        target,
                        host.error_format(),
                        &format!("OP_CALLBACK 载荷非法: {reason}"),
                        "bad_payload",
                        "protocol",
                    );
                }
            };
            let payload: Json = serde_json::from_slice(bytes).unwrap_or(Json::Null);
            let id = payload.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            let input = CallbackInput::parse(&payload);
            match registry().dispatch(id, input) {
                Ok(Dispatched::Value(ret)) => {
                    target.write(serde_json::json!({ "ret": ret }).to_string().as_bytes())
                }
                // M2（D3）：挂起走**状态码**——载荷里没有任何"我在挂起"的标记，
                // 因此"合法返回值恰好长得像标记"结构上不可能被误解。
                Ok(Dispatched::Pending) => STATUS_PENDING,
                Err(message) => write_error(
                    target,
                    host.error_format(),
                    &message,
                    "callback_failed",
                    "business",
                ),
            }
        }
        OP_CLEANUP => {
            let bytes = match a.try_as_bytes() {
                Ok(bytes) => bytes,
                Err(reason) => {
                    return write_error(
                        target,
                        host.error_format(),
                        &format!("OP_CLEANUP 载荷非法: {reason}"),
                        "bad_payload",
                        "protocol",
                    );
                }
            };
            let payload: Json = match serde_json::from_slice(bytes) {
                Ok(value) => value,
                Err(err) => {
                    return write_error(
                        target,
                        host.error_format(),
                        &format!("OP_CLEANUP 载荷不是合法 JSON: {err}"),
                        "bad_payload",
                        "protocol",
                    );
                }
            };
            let Some(id) = payload.get("id").and_then(|v| v.as_u64()) else {
                return write_error(
                    target,
                    host.error_format(),
                    "OP_CLEANUP 载荷缺少有效的 id",
                    "bad_payload",
                    "protocol",
                );
            };
            registry().run_cleanup(id);
            target.write(b"")
        }
        // **未知 op 必须原样返回 Unsupported**：这是 ABI 前向兼容的关键——
        // 新宿主 + 旧插件 = 优雅降级，而不是崩溃。
        _ => STATUS_UNSUPPORTED,
    }
}

/// panic 消息里的"死在哪一步"（诊断用；用户代码只有三个入口）。
fn phase_of(op: u32) -> &'static str {
    match op {
        OP_APPLY => "apply",
        OP_CALLBACK => "回调",
        OP_CLEANUP => "清理",
        OP_VOLATILE_APPLY => "volatile 更新",
        _ => "调用",
    }
}

/// 把 `catch_unwind` 截获的 panic 载荷转成一条可读消息。
///
/// 与 `cordis_core::panic_message` 同一实现，但**不能共用**：`cordis-abi`
/// 是独立 crate（插件只依赖它，不依赖内核），多十几行远比多一条依赖便宜。
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "未知的 panic 载荷".to_string()
    }
}

/// 声明一个插件并导出入口符号。
#[macro_export]
macro_rules! cordis_plugin {
    (
        name: $name:expr,
        $( version: $version:expr, )?
        $( inject: $inject:expr, )?
        $( optional_inject: $optional_inject:expr, )?
        $( volatile: $volatile:expr, )?
        $( provision: $provision:expr, )?
        $( schema: $schema:expr, )?
        apply: $apply:expr $(,)?
    ) => {
        static __CORDIS_DESC: $crate::sdk::DescSlot = $crate::sdk::DescSlot::new();

        #[no_mangle]
        pub extern "C" fn cordis_plugin_v1() -> *const $crate::PluginDesc {
            __CORDIS_DESC.get_or_init_catching(|| {
                $crate::sdk::build_plugin_with_capabilities(
                    $name,
                    $crate::__inject!($($inject)?),
                    $crate::__optional_inject!($($optional_inject)?),
                    $crate::__volatile!($($volatile)?),
                    $crate::__provision!($($provision)?),
                    $crate::__schema!($($schema)?),
                    $crate::__version!($($version)?),
                    $apply,
                )
            })
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __version {
    () => {
        None
    };
    ($text:expr) => {
        Some($text)
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __optional_inject {
    () => {
        &[]
    };
    ($list:expr) => {
        &$list
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __schema {
    () => {
        None
    };
    ($text:expr) => {
        Some($text)
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __provision {
    () => {
        &[]
    };
    ($list:expr) => {
        &$list
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __volatile {
    () => {
        &[]
    };
    ($list:expr) => {
        &$list
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __inject {
    () => {
        &[]
    };
    ($list:expr) => {
        &$list
    };
}

/// 入口符号名（与 `ENTRY_SYMBOL` 一致，插件作者一般不需要直接引用）。
pub const PLUGIN_ENTRY: &[u8] = ENTRY_SYMBOL;
