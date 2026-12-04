//! 宿主可装配的 Fail-Closed 调用拦截器平面（ADR 0014 平面二）。
//!
//! - 安装入口收敛于 [`crate::App::add_call_interceptor`]（不挂在公开 `Store` 上）；
//! - `before_call` 在服务校验通过后、提供者执行前按注册顺序运行（值调用与流式调用统一）；
//! - 任一拦截器返回 `Deny`、`Err` 或发生同步/异步 panic 时立即 fail-closed 终止调用；
//! - `after_call` 在调用结算后按逆序通知（同样隔离 panic）。

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use crate::{panic_message, BoxFuture, CallerIdentity, CancelToken, Config, ErrorPayload, Outcome};

/// 传递给 [`CallInterceptor`] 的不可变调用上下文快照。
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct CallInvocation {
    pub service: Arc<str>,
    pub version: u32,
    pub method: Arc<str>,
    pub is_stream: bool,
    pub call_id: u64,
    pub parent_call_id: u64,
    pub caller: CallerIdentity,
    pub callee_uid: u64,
    pub callee_plugin: Arc<str>,
    pub correlation_id: Option<Arc<str>>,
    pub caller_meta: Option<Config>,
}

/// [`CallInterceptor::before_call`] 的拦截决策。
#[derive(Debug)]
pub enum InterceptDecision {
    /// 放行并沿用当前参数。
    Allow,
    /// 放行并使用改写后的参数继续下游拦截器与提供者。
    AllowWithArgs(Config),
    /// 拒绝本次调用（fail-closed），直接向调用方返回结构化 [`ErrorPayload`]。
    Deny(ErrorPayload),
}

/// 宿主级服务调用拦截器（同时覆盖 T1/T2/T3 的 `call_iface` 与 `call_iface_stream`）。
pub trait CallInterceptor: Send + Sync + 'static {
    /// 拦截器标识名（用于 panic 诊断与审计日志）。
    fn name(&self) -> &str;

    /// 调用提供者之前的异步拦截点（可审查、拒绝或改写参数）。
    fn before_call(
        &self,
        _call: CallInvocation,
        _args: Config,
        _cancel: CancelToken,
    ) -> BoxFuture<std::result::Result<InterceptDecision, ErrorPayload>> {
        Box::pin(async { Ok(InterceptDecision::Allow) })
    }

    /// 调用结算后的同步观测点（无论成功、业务错误或取消均会触发）。
    ///
    /// 仅对已进入过 `before_call` 的拦截器按逆序配对回调（对称 unwind）。
    fn after_call(&self, _call: &CallInvocation, _outcome: &Outcome, _elapsed: Duration) {}
}

struct CatchUnwindFuture<F> {
    inner: F,
}

impl<F: Future + Unpin> Future for CatchUnwindFuture<F> {
    type Output = std::result::Result<F::Output, Box<dyn std::any::Any + Send>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match std::panic::catch_unwind(AssertUnwindSafe(|| Pin::new(&mut this.inner).poll(cx))) {
            Ok(Poll::Ready(val)) => Poll::Ready(Ok(val)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

fn interceptor_panic_error(name: &str, payload: &(dyn std::any::Any + Send)) -> ErrorPayload {
    ErrorPayload::new(format!(
        "call interceptor `{name}` panicked (fail-closed): {}",
        panic_message(payload)
    ))
    .with_code("interceptor_panic")
    .with_category("internal")
    .with_certainty("not_executed")
    .with_retry("never")
}

/// 按注册顺序执行 `before_call` 链；任一拒绝、错误或 panic 立即 fail-closed 返回。
///
/// 在进入每个拦截器前推进 `entered_count`，保证后续 `after_call` 仅对实际进入过的拦截器对称逆序回调。
pub(crate) async fn run_before_interceptors(
    interceptors: &[Arc<dyn CallInterceptor>],
    call: &CallInvocation,
    mut args: Config,
    cancel: &CancelToken,
    entered_count: &std::sync::atomic::AtomicUsize,
) -> std::result::Result<Config, Box<ErrorPayload>> {
    for (idx, interceptor) in interceptors.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(Box::new(
                ErrorPayload::new("call cancelled during interceptor chain")
                    .with_code("host_cancel")
                    .with_category("cancel")
                    .with_certainty("not_executed")
                    .with_retry("unknown"),
            ));
        }
        entered_count.store(idx + 1, std::sync::atomic::Ordering::Release);
        let fut = match std::panic::catch_unwind(AssertUnwindSafe(|| {
            interceptor.before_call(call.clone(), args.clone(), cancel.clone())
        })) {
            Ok(f) => f,
            Err(payload) => {
                return Err(Box::new(interceptor_panic_error(
                    interceptor.name(),
                    &*payload,
                )));
            }
        };
        let decision = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(Box::new(
                    ErrorPayload::new("call cancelled during interceptor chain")
                        .with_code("host_cancel")
                        .with_category("cancel")
                        .with_certainty("not_executed")
                        .with_retry("unknown"),
                ));
            }
            res = CatchUnwindFuture { inner: fut } => match res {
                Ok(Ok(d)) => d,
                Ok(Err(err)) => return Err(Box::new(err)),
                Err(payload) => {
                    return Err(Box::new(interceptor_panic_error(
                        interceptor.name(),
                        &*payload,
                    )));
                }
            },
        };
        match decision {
            InterceptDecision::Allow => {}
            InterceptDecision::AllowWithArgs(next_args) => {
                args = next_args;
            }
            InterceptDecision::Deny(err) => return Err(Box::new(err)),
        }
    }
    Ok(args)
}

/// 按逆序执行 `after_call` 通知（仅覆盖已进入 `before_call` 的前 `entered_count` 个拦截器）；
/// 单个观测器 panic 不会影响其他观测器或调用结算。
pub(crate) fn run_after_interceptors(
    interceptors: &[Arc<dyn CallInterceptor>],
    entered_count: usize,
    call: &CallInvocation,
    outcome: &Outcome,
    elapsed: Duration,
) {
    let limit = entered_count.min(interceptors.len());
    for interceptor in interceptors[..limit].iter().rev() {
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
            interceptor.after_call(call, outcome, elapsed);
        }));
    }
}
