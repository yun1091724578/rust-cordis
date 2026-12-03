//! 插件侧回调注册表与一次性续延分发（从 `sdk.rs` 拆分）。

use super::volatile::{forget_volatile, VolatileOwner};
use super::{AsyncHandler, AsyncIfaceFn, AsyncReply, CallbackInput, Cleanup, Handler, Json};
use crate::ErrorPayload;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// 三种回调分层存放，语义各不相同：
/// - `handlers`：**长期有效**（事件监听、接口方法分发），随插件卸载而失效；
/// - `continuations`：**一次性**（`call_iface` / `dispatch` 的结果回调）；
/// - `cleanups`：**一次性**，卸载时执行。
///
/// 把续延做成一次性，是对"宿主可能内联回调也可能稍后回调"这一事实的直接编码：
/// 无论走哪条路径，续延都恰好被执行一次——**不需要调用方自己去重**。
#[derive(Default)]
pub(super) struct Registry {
    pub(super) handlers: Mutex<HashMap<u64, Handler>>,
    /// **可挂起**的监听器（M2）：与 `handlers` 同 id 空间，分表存放。
    pub(super) async_handlers: Mutex<HashMap<u64, AsyncHandler>>,
    /// **可挂起的接口方法**（ADR 0001 §4）：按"方法名 → 方法体"分表，同样按 id 索引。
    ///
    /// 与 `handlers` 的区别只在"能不能挂起"；与 `async_handlers` 的区别在
    /// `AsyncHandler` 只拿到 `(args, dispatch_id)`，而这里要按 `method` 二次分派
    /// （方法名是契约，见 `provide_iface` 的说明）。
    pub(super) async_ifaces: Mutex<HashMap<u64, Arc<HashMap<String, AsyncIfaceFn>>>>,
    continuations: Mutex<HashMap<u64, Continuation>>,
    cleanups: Mutex<HashMap<u64, Cleanup>>,
    /// `(owner_handle, dispatch_id)` → 一次性协作取消回调（`OP_CANCEL`）。
    cancel_handlers: Mutex<HashMap<(u64, u64), CancelHandler>>,
    /// 回调 id → 注册它的实例句柄。`OP_DISPOSE` 只清这个实例的登记，
    /// 同一个 cdylib 挂多个实例时不会互相拆台。
    pub(super) owners: Mutex<HashMap<u64, u64>>,
    /// `OP_APPLY` 失败但仍保留待宿主 `OP_CLEANUP` 执行的清理闭包的实例句柄集合；
    /// 最后一条 cleanup 跑完后自动回收该实例的 volatile 副本。
    pub(super) failed_apply_owners: Mutex<HashSet<u64>>,
    next: AtomicU64,
}

/// 回调的返回形态（内部）：普通值，或"挂起，稍后经 `ctx_fulfill` 结算"。
pub(super) enum Dispatched {
    Value(Json),
    Pending,
}

pub(super) type TextContinuation = Box<dyn FnOnce(Result<Json, String>) + Send>;
pub(super) type DetailedContinuation = Box<dyn FnOnce(Result<Json, ErrorPayload>) + Send>;
pub(super) type CancelHandler = Box<dyn FnOnce(ErrorPayload) + Send>;

/// 续延的两种读取面：旧字符串面保持原签名，详细面接收完整 [`ErrorPayload`]。
/// 两种都只在宿主交付时消费一次；旧面只取 `.error`，不改变调用结果。
enum Continuation {
    Text(TextContinuation),
    Detailed(DetailedContinuation),
}

impl Registry {
    fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn remember(&self, id: u64, owner: u64) {
        self.owners.lock().unwrap().insert(id, owner);
    }

    pub(super) fn register_handler_for(&self, owner: u64, handler: Handler) -> u64 {
        let id = self.next_id();
        self.handlers.lock().unwrap().insert(id, handler);
        self.remember(id, owner);
        id
    }

    pub(super) fn register_async_handler_for(&self, owner: u64, handler: AsyncHandler) -> u64 {
        let id = self.next_id();
        self.async_handlers.lock().unwrap().insert(id, handler);
        self.remember(id, owner);
        id
    }

    pub(super) fn register_async_iface_for(
        &self,
        owner: u64,
        table: HashMap<String, AsyncIfaceFn>,
    ) -> u64 {
        let id = self.next_id();
        self.async_ifaces
            .lock()
            .unwrap()
            .insert(id, Arc::new(table));
        self.remember(id, owner);
        id
    }

    fn register_continuation_for(&self, owner: u64, continuation: Continuation) -> u64 {
        let id = self.next_id();
        self.continuations.lock().unwrap().insert(id, continuation);
        self.remember(id, owner);
        id
    }

    pub(super) fn register_text_continuation_for(
        &self,
        owner: u64,
        continuation: TextContinuation,
    ) -> u64 {
        self.register_continuation_for(owner, Continuation::Text(continuation))
    }

    pub(super) fn register_detailed_continuation_for(
        &self,
        owner: u64,
        continuation: DetailedContinuation,
    ) -> u64 {
        self.register_continuation_for(owner, Continuation::Detailed(continuation))
    }

    pub(super) fn register_cleanup_for(&self, owner: u64, cleanup: Cleanup) -> u64 {
        let id = self.next_id();
        self.cleanups.lock().unwrap().insert(id, cleanup);
        self.remember(id, owner);
        id
    }

    pub(super) fn register_cancel(&self, owner: u64, dispatch_id: u64, handler: CancelHandler) {
        let prev = self
            .cancel_handlers
            .lock()
            .unwrap()
            .insert((owner, dispatch_id), handler);
        drop(prev);
    }

    pub(super) fn forget_cancel(&self, owner: u64, dispatch_id: u64) {
        let removed = self
            .cancel_handlers
            .lock()
            .unwrap()
            .remove(&(owner, dispatch_id));
        drop(removed);
    }

    pub(super) fn fire_cancel(&self, owner: u64, dispatch_id: u64, payload: ErrorPayload) {
        let handler = self
            .cancel_handlers
            .lock()
            .unwrap()
            .remove(&(owner, dispatch_id));
        if let Some(handler) = handler {
            let _owner = VolatileOwner::enter(Some(owner));
            handler(payload);
        }
    }

    fn clear_cancels_for_owner(&self, owner: u64) {
        let handlers: Vec<CancelHandler> = {
            let mut map = self.cancel_handlers.lock().unwrap();
            let keys: Vec<(u64, u64)> = map
                .keys()
                .copied()
                .filter(|(registered, _)| *registered == owner)
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for handler in handlers {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(handler)));
        }
    }

    /// 清掉某个实例注册的全部回调（`OP_DISPOSE` 的收尾）。
    ///
    /// 逐条在 `catch_unwind` 内释放用户闭包，避免单个闭包的 `Drop` panic 中止剩余回调
    /// 与 `forget_volatile` 清理。
    pub(super) fn dispose_owner(&self, owner: u64) {
        self.failed_apply_owners.lock().unwrap().remove(&owner);
        self.clear_cancels_for_owner(owner);
        let ids: Vec<u64> = self
            .owners
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, registered)| **registered == owner)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.forget_catching_panic(id);
        }
    }

    /// `OP_APPLY` 失败（返回 `Err` 或 panic）时的实例回收：
    /// 立即释放 `on` / `provide_iface` / 续延等回调，但**保留 `ctx.effect` 登记的清理闭包**，
    /// 让宿主 `Fiber::fail` 回滚恢复栈按严格 LIFO 投递 `OP_CLEANUP` 真正执行它们（与 T1 一致）。
    ///
    /// 返回 `true` 表示该实例没有待运行的 cleanup，调用方可立即回收 volatile 副本；
    /// 返回 `false` 表示仍有待运行 cleanup，由最后一条 `run_cleanup` 结束后回收 volatile。
    pub(super) fn dispose_owner_on_apply_failure(&self, owner: u64) -> bool {
        self.clear_cancels_for_owner(owner);
        let cleanup_ids: HashSet<u64> = self.cleanups.lock().unwrap().keys().copied().collect();
        let (non_cleanup_ids, has_cleanups) = {
            let owners = self.owners.lock().unwrap();
            let mut non_cleanups = Vec::new();
            let mut has_cleanups = false;
            for (&id, &registered) in owners.iter() {
                if registered == owner {
                    if cleanup_ids.contains(&id) {
                        has_cleanups = true;
                    } else {
                        non_cleanups.push(id);
                    }
                }
            }
            (non_cleanups, has_cleanups)
        };
        // 先更新失败账本再析构用户闭包，确保账本状态与清理结果完全一致。
        if has_cleanups {
            self.failed_apply_owners.lock().unwrap().insert(owner);
        } else {
            self.failed_apply_owners.lock().unwrap().remove(&owner);
        }
        for id in non_cleanup_ids {
            self.forget_catching_panic(id);
        }
        !has_cleanups
    }

    fn has_cleanups_for(&self, owner: u64) -> bool {
        let cleanup_ids: Vec<u64> = self.cleanups.lock().unwrap().keys().copied().collect();
        if cleanup_ids.is_empty() {
            return false;
        }
        let owners = self.owners.lock().unwrap();
        cleanup_ids
            .iter()
            .any(|id| owners.get(id).copied() == Some(owner))
    }

    /// 先查一次性续延，再查长期 handler。取出来后**立即放锁再执行**，
    /// 因此回调里可以安全地再注册 / 再派发（宿主会重入到这里）。
    pub(super) fn dispatch(&self, id: u64, input: CallbackInput) -> Result<Dispatched, String> {
        // 作用域守卫必须覆盖整个回调（包括一次性续延）：`volatile(path)` 靠它找到当前实例。
        let owner = self.owners.lock().unwrap().get(&id).copied();
        let _owner = VolatileOwner::enter(owner);
        // 续延路径：宿主异步完成时回调同一个 id，载荷里带 `result` 或 `error`。
        if self.continuations.lock().unwrap().contains_key(&id) {
            self.complete(id, &input.args.first().cloned().unwrap_or(Json::Null));
            return Ok(Dispatched::Value(Json::Null));
        }
        let handler = { self.handlers.lock().unwrap().get(&id).cloned() };
        if let Some(handler) = handler {
            return handler(input).map(Dispatched::Value);
        }
        // **可挂起的接口方法**（ADR 0001 §4）：接口只占一个回调 id，这里按方法名二次分派。
        let table = { self.async_ifaces.lock().unwrap().get(&id).cloned() };
        if let Some(table) = table {
            let method = input.method.clone().unwrap_or_default();
            let Some(handler) = table.get(&method).cloned() else {
                return Err(format!(
                    "service \"{}\" 没有方法 \"{}\"；可用: {:?}",
                    input.event,
                    method,
                    table.keys().collect::<Vec<_>>()
                ));
            };
            let dispatch_id = input.dispatch_id;
            return handler(input.arg(), input.meta.clone(), dispatch_id).map(
                |reply| match reply {
                    AsyncReply::Reply(value) => Dispatched::Value(value),
                    AsyncReply::Pending => Dispatched::Pending,
                },
            );
        }
        // **可挂起**的监听器（M2）：`Pending` 会变成线上状态码 `STATUS_PENDING`。
        let handler = { self.async_handlers.lock().unwrap().get(&id).cloned() };
        if let Some(handler) = handler {
            let dispatch_id = input.dispatch_id;
            return handler(input.args, dispatch_id).map(|reply| match reply {
                AsyncReply::Reply(value) => Dispatched::Value(value),
                AsyncReply::Pending => Dispatched::Pending,
            });
        }
        Err(format!("未知的回调 id {id}"))
    }

    /// 消费一个续延。**取出即删**，所以内联路径与兜底路径合计恰好执行一次。
    pub(super) fn complete(&self, id: u64, payload: &Json) {
        let result = if !payload.is_object() {
            Err(ErrorPayload::new("宿主回调载荷不是 JSON 对象"))
        } else {
            match payload.get("error") {
                Some(Json::String(message)) => Err(ErrorPayload::from_json(&payload.to_string())
                    .unwrap_or_else(|| ErrorPayload::new(message.clone()))),
                Some(_) => Err(ErrorPayload::new("宿主错误载荷里的 error 字段不是字符串")),
                None => Ok(payload.get("result").cloned().unwrap_or(Json::Null)),
            }
        };
        self.finish(id, result);
    }

    /// 把一个续延结算成失败；用于宿主返回了无法解释的成功信封时，绝不降级成
    /// `Ok(null)`。
    pub(super) fn fail(&self, id: u64, message: String) {
        self.finish(id, Err(ErrorPayload::new(message)));
    }

    fn finish(&self, id: u64, result: Result<Json, ErrorPayload>) {
        let Some((continuation, owner)) = self.take_continuation(id) else {
            return;
        };
        let _owner = VolatileOwner::enter(owner);
        match continuation {
            Continuation::Text(callback) => callback(result.map_err(|payload| payload.error)),
            Continuation::Detailed(callback) => callback(result),
        }
    }

    fn take_continuation(&self, id: u64) -> Option<(Continuation, Option<u64>)> {
        let continuation = self.continuations.lock().unwrap().remove(&id);
        let owner = self.owners.lock().unwrap().remove(&id);
        continuation.map(|continuation| (continuation, owner))
    }

    /// 撤销一个**从未被使用**的续延（流式推送在窗口内成功时，那次登记的回调
    /// 不会再被触发）。取出即删，重复撤销无害。
    pub(super) fn forget(&self, id: u64) {
        // id 空间全局唯一；把可能落在任一张表里的登记一起清掉。
        //
        // 注意**先取出、后析构**：回调闭包捕获的对象可能在自己的 `Drop` 里
        // 重新进入 SDK（注销其它回调、注册新监听器）。如果在 `MutexGuard`
        // 存活期间丢弃 `Handler`/`Continuation`，析构就会在同一张表上重入死锁。
        // 绑到局部变量后，所有锁都在语句结束时释放，真正的析构发生在函数末尾。
        let handler = self.handlers.lock().unwrap().remove(&id);
        let async_handler = self.async_handlers.lock().unwrap().remove(&id);
        let async_iface = self.async_ifaces.lock().unwrap().remove(&id);
        let continuation = self.continuations.lock().unwrap().remove(&id);
        let cleanup = self.cleanups.lock().unwrap().remove(&id);
        let owner = self.owners.lock().unwrap().remove(&id);
        drop((
            handler,
            async_handler,
            async_iface,
            continuation,
            cleanup,
            owner,
        ));
    }

    /// 与 [`Self::forget`] 相同的摘表与锁外析构语义，但每个用户对象的 `Drop` 均包在独立
    /// `catch_unwind` 内，供批量回收（`OP_DISPOSE` / `OP_APPLY` 失败）防单点 panic 中断。
    fn forget_catching_panic(&self, id: u64) {
        let handler = self.handlers.lock().unwrap().remove(&id);
        let async_handler = self.async_handlers.lock().unwrap().remove(&id);
        let async_iface = self.async_ifaces.lock().unwrap().remove(&id);
        let continuation = self.continuations.lock().unwrap().remove(&id);
        let cleanup = self.cleanups.lock().unwrap().remove(&id);
        let _owner = self.owners.lock().unwrap().remove(&id);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(handler)));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(async_handler)));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(async_iface)));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(continuation)));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(cleanup)));
    }

    pub(super) fn run_cleanup(&self, id: u64) {
        struct ApplyFailureVolatileGuard<'a> {
            registry: &'a Registry,
            owner: Option<u64>,
        }
        impl Drop for ApplyFailureVolatileGuard<'_> {
            fn drop(&mut self) {
                let Some(owner) = self.owner else { return };
                let should_forget = {
                    let mut failed = self.registry.failed_apply_owners.lock().unwrap();
                    if failed.contains(&owner) && !self.registry.has_cleanups_for(owner) {
                        failed.remove(&owner);
                        true
                    } else {
                        false
                    }
                };
                if should_forget {
                    forget_volatile(owner);
                }
            }
        }
        let cleanup = self.cleanups.lock().unwrap().remove(&id);
        let owner = self.owners.lock().unwrap().remove(&id);
        let _volatile_guard = ApplyFailureVolatileGuard {
            registry: self,
            owner,
        };
        if let Some(cleanup) = cleanup {
            let _owner = VolatileOwner::enter(owner);
            cleanup();
        }
    }
}

/// 内联路径：宿主已经把结果带回来了，插件自己把续延消费掉。
///
/// `pending: true` 表示结果会通过 `OP_CALLBACK` 送到同一个续延 id 上，
/// 此时**什么也不做**——这正是"插件不需要区分两条路径"的落点。
pub(super) fn settle_inline(continuation: u64, response: &[u8]) {
    let parsed: Json = match serde_json::from_slice::<Json>(response) {
        Ok(value) if value.is_object() => value,
        Ok(_) => {
            registry().fail(continuation, "宿主返回的内联响应不是 JSON 对象".to_string());
            return;
        }
        Err(err) => {
            registry().fail(
                continuation,
                format!("宿主返回的内联响应不是合法 JSON: {err}"),
            );
            return;
        }
    };
    match parsed.get("pending") {
        Some(value) if value.as_bool() == Some(true) => return,
        Some(value) if value.as_bool() == Some(false) => {}
        Some(_) => {
            registry().fail(
                continuation,
                "宿主内联响应的 pending 字段不是布尔值".to_string(),
            );
            return;
        }
        None => {}
    }
    registry().complete(continuation, &parsed);
}

pub(super) fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::default)
}
