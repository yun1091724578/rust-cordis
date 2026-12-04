//! 服务调用的逐跳记录（ADR 0009）。
//!
//! 记录由宿主写入；`call_id` 复用入站派发 id，`parent_call_id` 由宿主在
//! iface 入站与续延交付两个窗口压栈推出。内核只负责在解析/校验失败时补一条
//! `call_id = 0` 的记录，并提供发起方 uid 的 poll 级作用域。
#![allow(clippy::missing_const_for_thread_local)]

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{BoxFuture, Result};

/// 一次调用的结局。`Err` 里是错误码（如 `HOST_TIMEOUT` / `host_panic`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Err(Box<str>),
}

/// 一条逐跳记录。
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct TraceRecord {
    /// 完成时刻（Unix 毫秒）。
    pub ts_ms: u64,
    /// `service.method`；解析失败时仍写请求的名字。
    pub name: Box<str>,
    /// 入站派发 id；解析/校验失败、仅出站超时或宿主 poll 边界 panic 时为 0。
    pub call_id: u64,
    /// 发起时调用作用域的栈顶；0 = 根/未归因。
    pub parent_call_id: u64,
    /// 发起方 fiber 的 uid（根为 `UID_ROOT`）。
    pub caller_uid: u64,
    /// 实现方 fiber 的 uid；解析失败/仅出站超时/poll 边界 panic/NoRuntime 时为 0，
    /// 根实现也是 0（`UID_ROOT`）。
    pub callee_uid: u64,
    /// 实现方运行时名；未记到实现方时退化为请求的服务名，根实现为 `"root"`。
    pub callee_plugin: Box<str>,
    /// 关联标识（如多会话并发下的 `session_id` / `run_id`，ADR 0009 §2.2）；未绑定时为 `None`。
    pub correlation_id: Option<Arc<str>>,
    /// 实现方变体的内容哈希或版本指纹（如 T2 动态库 / T3 worker 二进制的 64 位 SHA-256，或 T1 自定义指纹）；未提供时为 `None`。
    pub variant_sha256: Option<Arc<str>>,
    pub elapsed: Duration,
    pub outcome: Outcome,
}

impl TraceRecord {
    /// 构造一条逐跳记录（`variant_sha256` 默认为 `None`，可通过 [`Self::with_variant_sha256`] 附加）。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ts_ms: u64,
        name: impl Into<Box<str>>,
        call_id: u64,
        parent_call_id: u64,
        caller_uid: u64,
        callee_uid: u64,
        callee_plugin: impl Into<Box<str>>,
        correlation_id: Option<Arc<str>>,
        elapsed: Duration,
        outcome: Outcome,
    ) -> Self {
        Self {
            ts_ms,
            name: name.into(),
            call_id,
            parent_call_id,
            caller_uid,
            callee_uid,
            callee_plugin: callee_plugin.into(),
            correlation_id,
            variant_sha256: None,
            elapsed,
            outcome,
        }
    }

    /// 附加实现方变体的内容哈希或版本指纹。
    pub fn with_variant_sha256(mut self, variant_sha256: Option<Arc<str>>) -> Self {
        self.variant_sha256 = variant_sha256;
        self
    }
}

/// 记录出口。实现必须同步、不阻塞调用线程、不重入宿主；内部可以用短锁保护
/// 自己的状态（宿主不对实现做无锁要求）。
pub trait TraceSink: Send + Sync {
    fn record(&self, record: TraceRecord);
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

thread_local! {
    /// 当前 poll 期间的发起方 uid（ADR 0009 §2.2：只覆盖“最近一次 iface 调用”）。
    static CALLER_UID: Cell<u64> = const { Cell::new(0) };
    /// 当前 poll / 回调执行窗口的关联标识（ADR 0009 §2.2：支持多会话并发归因）。
    static CORRELATION_ID: RefCell<Option<Arc<str>>> = const { RefCell::new(None) };
    /// 当前执行窗口的活跃调用 Span ID（ADR 0014 平面一：载体无关调用树；0 表示无活跃 Span）。
    static CURRENT_SPAN_ID: Cell<u64> = const { Cell::new(0) };
}

/// 当前执行窗口的活跃调用 Span ID；不在任何调用 Span 内时为 0。
pub fn current_call_id() -> u64 {
    CURRENT_SPAN_ID.with(Cell::get)
}

/// 调用 Span 作用域的 RAII 守卫：析构时恢复上一个 Span ID（含 unwind 路径）。
pub struct CallSpanGuard {
    previous: u64,
}

impl Drop for CallSpanGuard {
    fn drop(&mut self) {
        CURRENT_SPAN_ID.with(|cell| cell.set(self.previous));
    }
}

/// 在当前线程的同步执行窗口内设置活跃调用 Span ID，离开作用域自动恢复。
pub fn enter_call_span(call_id: u64) -> CallSpanGuard {
    let previous = CURRENT_SPAN_ID.with(|cell| cell.replace(call_id));
    CallSpanGuard { previous }
}

/// 把调用 Span ID 绑定到任意异步 Future：每次 `poll` 前进入、返回或 panic 后恢复。
pub struct ScopedCallSpan<F> {
    call_id: u64,
    inner: F,
}

impl<F: Future + Unpin> Future for ScopedCallSpan<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let _guard = (this.call_id != 0).then(|| enter_call_span(this.call_id));
        Pin::new(&mut this.inner).poll(cx)
    }
}

/// 在给定调用 Span ID 作用域内驱动一个异步 Future。
pub fn scope_call_span<F: Future>(call_id: u64, future: F) -> ScopedCallSpan<Pin<Box<F>>> {
    ScopedCallSpan {
        call_id,
        inner: Box::pin(future),
    }
}

/// 当前调用方的 fiber uid；不在任何调用作用域内时为 0。
pub fn current_caller_uid() -> u64 {
    CALLER_UID.with(Cell::get)
}

/// 当前执行窗口的关联标识；未绑定时为 `None`。
pub fn current_correlation_id() -> Option<Arc<str>> {
    CORRELATION_ID.with(|cell| cell.borrow().clone())
}

/// 关联标识作用域的 RAII 守卫：析构时恢复上一个值（含 unwind 路径）。
pub struct CorrelationGuard {
    previous: Option<Arc<str>>,
}

impl Drop for CorrelationGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CORRELATION_ID.with(|cell| {
            *cell.borrow_mut() = previous;
        });
    }
}

/// 在当前线程的同步执行窗口内设置关联标识，离开作用域自动恢复。
///
/// 宿主在入站/续延交付窗口调用它，使跨 `STATUS_PENDING` 的并发会话仍保持
/// 各自的 `correlation_id` 而不互相串线。
pub fn enter_correlation(id: Option<Arc<str>>) -> CorrelationGuard {
    let previous = CORRELATION_ID.with(|cell| std::mem::replace(&mut *cell.borrow_mut(), id));
    CorrelationGuard { previous }
}

/// 把关联标识绑定到任意异步 Future：每次 `poll` 前进入、返回或 panic 后恢复，
/// 跨 `.await` 与多线程 work-stealing 安全传播（零 `unsafe`）。
pub struct ScopedCorrelation<F> {
    id: Arc<str>,
    inner: F,
}

impl<F: Future + Unpin> Future for ScopedCorrelation<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let _guard = enter_correlation(Some(this.id.clone()));
        Pin::new(&mut this.inner).poll(cx)
    }
}

/// 在给定 `correlation_id` 作用域内驱动一个异步 Future。
pub fn scope_correlation<F: Future>(
    id: impl Into<Arc<str>>,
    future: F,
) -> ScopedCorrelation<Pin<Box<F>>> {
    ScopedCorrelation {
        id: id.into(),
        inner: Box::pin(future),
    }
}

/// 把 `uid`（及可选关联标识）放进 poll 级作用域：每次 poll 前设置、poll 后恢复。
///
/// 恢复用 RAII 守卫而不是 poll 后的直写：宿主会在 poll 边界 `catch_unwind`
/// 并继续运行，unwind 路径也必须把 thread-local 还原，否则 panic 之后
/// `current_caller_uid()` 或 `current_correlation_id()` 会污染后续会话。
///
/// 用 `Unpin` 包装而不是 `unsafe` 投影——`BoxFuture` 本身就是 `Unpin`。
pub struct ScopedCaller<F> {
    uid: u64,
    correlation_id: Option<Arc<str>>,
    call_span_id: u64,
    inner: F,
}

impl<F> ScopedCaller<F> {
    pub fn new(uid: u64, correlation_id: Option<Arc<str>>, inner: F) -> Self {
        Self {
            uid,
            correlation_id,
            call_span_id: 0,
            inner,
        }
    }

    pub(crate) fn with_call_span(mut self, call_id: u64) -> Self {
        self.call_span_id = call_id;
        self
    }
}

pub(crate) struct RestoreCaller(u64);

impl Drop for RestoreCaller {
    fn drop(&mut self) {
        CALLER_UID.with(|cell| cell.set(self.0));
    }
}

pub(crate) fn enter_caller_uid(uid: u64) -> RestoreCaller {
    let prev = CALLER_UID.with(|cell| cell.replace(uid));
    RestoreCaller(prev)
}

impl<F: Future + Unpin> Future for ScopedCaller<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let previous = CALLER_UID.with(|cell| cell.replace(this.uid));
        let _restore = RestoreCaller(previous);
        let _corr = this
            .correlation_id
            .as_ref()
            .map(|id| enter_correlation(Some(id.clone())));
        let _span = (this.call_span_id != 0).then(|| enter_call_span(this.call_span_id));
        Pin::new(&mut this.inner).poll(cx)
    }
}

/// 给一个内核 iface 调用套上 caller 与 correlation 作用域。
#[allow(dead_code)]
pub(crate) fn scope_caller<T: 'static>(
    future: BoxFuture<Result<T>>,
    caller_uid: u64,
    correlation_id: Option<Arc<str>>,
) -> BoxFuture<Result<T>> {
    Box::pin(ScopedCaller::new(caller_uid, correlation_id, future))
}

/// 给一个内核 iface 调用套上 caller、correlation 与调用 Span 作用域。
pub(crate) fn scope_caller_with_span<T: 'static>(
    future: BoxFuture<Result<T>>,
    caller_uid: u64,
    correlation_id: Option<Arc<str>>,
    call_span_id: u64,
) -> BoxFuture<Result<T>> {
    Box::pin(ScopedCaller::new(caller_uid, correlation_id, future).with_call_span(call_span_id))
}

/// 解析/校验失败时的记录（没有派发记录，`call_id = 0`）。
pub(crate) fn failed(
    name: String,
    parent_call_id: u64,
    caller_uid: u64,
    correlation_id: Option<Arc<str>>,
    service: &str,
    code: &str,
    started: std::time::Instant,
) -> TraceRecord {
    TraceRecord {
        ts_ms: now_ms(),
        name: name.into_boxed_str(),
        call_id: 0,
        parent_call_id,
        caller_uid,
        callee_uid: 0,
        callee_plugin: service.to_string().into_boxed_str(),
        correlation_id,
        variant_sha256: None,
        elapsed: started.elapsed(),
        outcome: Outcome::Err(code.into()),
    }
}

#[cfg(test)]
#[path = "trace_tests.rs"]
mod tests;
