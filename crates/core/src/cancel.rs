//! 取消令牌（M2c）：一次派发的**调用方**持有的撤销句柄。
//!
//! 语义（对齐 JS 的 `AbortSignal` 最小子集）：
//! - `clone` 是**共享**的：克隆体与原体是同一个令牌；
//! - `cancel()` **幂等**：第二次是无害空操作；
//! - `cancelled()` 挂起直到取消；**已取消时立即就绪**（不给调用方留一个
//!   永远挂住的 await）。
//!
//! 内核自己**不因取消而中断链**：令牌只是随 [`Call::cancel`](crate::Call)
//! 交给 handler 的"事实"。谁把在飞的挂起续延结算掉，是**载体层**的职责
//! （宿主侧的取消桥：`select!` 到 `cancelled()` 后 `remove`-then-settle）。
//! 这条分工让内核保持"无策略"，也让 T3 这类载体能自己决定取消的粒度。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    cancelled: AtomicBool,
    /// 唤醒等待者。`notify_waiters` 配合先 `enable()` 再检查原子位，避免丢唤醒。
    notify: tokio::sync::Notify,
    /// 派生子令牌的弱引用表：父取消时级联取消全部存活子令牌，并在登记时顺带清理已释放的弱引用，
    /// 保证长寿命父令牌（如 fiber 代次令牌）不会随短寿命子令牌线性增长。
    children: Mutex<Vec<Weak<Inner>>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造一个初始即为“已取消”态的令牌（用于已关闭/已处置上下文的 fail-closed 路径）。
    pub fn already_cancelled() -> Self {
        Self {
            inner: Arc::new(Inner {
                cancelled: AtomicBool::new(true),
                notify: tokio::sync::Notify::new(),
                children: Mutex::new(Vec::new()),
            }),
        }
    }

    /// 派生一个子令牌：父取消时自动取消子令牌；取消子令牌不影响父令牌。
    pub fn child(&self) -> Self {
        let child = Self::new();
        self.link_child(&child);
        child
    }

    /// 构造一个聚合令牌：任一父令牌取消（或已取消）时自动取消该聚合令牌。
    ///
    /// 相比在热点循环中对多枚令牌反复 `select_all(Box::pin(...))`，调用方只需等待这一枚
    /// 聚合令牌的单个 `Notify`，实现零热路径堆分配、O(1) 取消检查且无后台转发任务。
    pub fn link_all<'a>(parents: impl IntoIterator<Item = &'a CancelToken>) -> Self {
        let combined = Self::new();
        for parent in parents {
            parent.link_child(&combined);
            if combined.is_cancelled() {
                break;
            }
        }
        combined
    }

    fn link_child(&self, child: &CancelToken) {
        if Arc::ptr_eq(&self.inner, &child.inner) {
            return;
        }
        if self.is_cancelled() {
            child.cancel();
            return;
        }
        let already = {
            let mut guard = self
                .inner
                .children
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.is_cancelled() {
                true
            } else {
                if guard.len() == guard.capacity() && !guard.is_empty() {
                    guard.retain(|w| w.strong_count() > 0);
                }
                guard.push(Arc::downgrade(&child.inner));
                false
            }
        };
        if already {
            child.cancel();
        }
    }

    /// 撤销这次派发，并迭代级联撤销所有派生子令牌。**幂等**且防环、防栈溢出。
    pub fn cancel(&self) {
        let mut stack = vec![Arc::clone(&self.inner)];
        while let Some(node) = stack.pop() {
            if node.cancelled.swap(true, Ordering::SeqCst) {
                continue;
            }
            let children = {
                let mut guard = node
                    .children
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                std::mem::take(&mut *guard)
            };
            node.notify.notify_waiters();
            for weak in children {
                if let Some(child) = weak.upgrade() {
                    stack.push(child);
                }
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// 挂起直到取消；已取消时立即返回。
    pub async fn cancelled(&self) {
        loop {
            // 先注册再检查原子位，避免多个并发等待者在首次 poll 前错过 `notify_waiters()`。
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}
