//! 对账推进点上的 `#[cfg(test)]` 测试闸门与同步回调（从 `loader.rs` 拆分）。

use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};

/// 一次对账的**推进点**上的测试闸门（`#[cfg(test)]`）。
///
/// 每个点是独立的 `Option<Arc<TestGate>>`：测试装一个、用一次、再
/// [`super::LoaderState::clear_hooks`] 摘掉，后续轮次不会被同一个闸门绊住。
#[derive(Default)]
pub(super) struct AdoptHooks {
    /// `reload` 解析完成之后（还没预检、没登记）。
    pub(super) after_parse: Mutex<Option<Arc<TestGate>>>,
    /// `reconcile_once_inner` 的预检之后、采纳之前（已持 `mutation`）。
    pub(super) before_adopt: Mutex<Option<Arc<TestGate>>>,
    /// `adopt` 的 `config_gate` 段内：校验通过、写树之前（**持闸门、同步**）。
    pub(super) inside_gate: Mutex<Option<Arc<BlockGate>>>,
    /// `ReconcileDriver::drop` 里：候选已回填、单飞位**还没**放开（**同步回调**）。
    ///
    /// 这个瞬间就是"回填 → 清位"的两条指令之间：此刻登记的更新候选，它的
    /// `drive_pending` 仍会读到 `true` 而返回 `None`。回调而不是闸门：`Drop` 不能
    /// await，而阻塞一个 worker 会连带卡住 timer driver。
    pub(super) before_release_flight: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// 提交观察者**已进入**的到达信号（每实例一份 `Semaphore`，不是闸门）。
    ///
    /// 观察者不在这里停：报到后继续去取 `config_gate`。测试用它把"回写任务真的跑到
    /// 观察者里了"变成一个可观测的前提——否则"回写还没完成"只能靠墙钟猜，慢 CI 上
    /// "任务还没被调度"会被误读成"被闸门挡住了"（假绿）。
    pub(super) commit_entered: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// `reload_one` 里**暂存之后、打开暂存副本之前**（O9）。
    ///
    /// 回调而不是闸门：这个瞬间没有 `.await` 点（持着 `mutation`、流水线是同步的），
    /// 而测试要做的动作（用别的字节覆盖 `.rN`）本身也是同步的。回调在 `open_staged_verified`
    /// 之前**就地**执行，于是"校验的到底是哪个字节"变成一个确定性的断言，而不是
    /// 靠 sleep 去赌竞态窗口。
    pub(super) before_staged_open: Mutex<Option<StagedOpenHook>>,
}

/// 暂存副本落地之后、被打开之前的同步回调（O9，`#[cfg(test)]`）。
pub(super) type StagedOpenHook = Arc<dyn Fn(&Path) + Send + Sync>;

impl AdoptHooks {
    pub(super) async fn pass_after_parse(&self) {
        let gate = self.after_parse.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.pass().await;
        }
    }

    pub(super) async fn pass_before_adopt(&self) {
        let gate = self.before_adopt.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.pass().await;
        }
    }

    /// 同步版：`adopt` 的 `config_gate` 段里没有 `.await` 点可用，只能用阻塞闸门。
    pub(super) fn pass_inside_gate(&self) {
        let gate = self.inside_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.pass();
        }
    }

    /// 同步版：`Drop` 里没有 `.await` 点可用；也**不能阻塞**——堵住一个 runtime worker
    /// 会把 timer driver 一起卡住（同 runtime 里的 `sleep` 再也不推进）。
    pub(super) fn pass_before_release_flight(&self) {
        let hook = self.before_release_flight.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// 同步版：提交观察者入口报到（只给许可、不阻塞）。
    pub(super) fn pass_commit_entered(&self) {
        let signal = self.commit_entered.lock().unwrap().clone();
        if let Some(signal) = signal {
            signal.add_permits(1);
        }
    }

    /// 同步版：暂存副本已落地、还没被打开（O9）。回调拿到的是**那个** `.rN` 路径。
    pub(super) fn pass_before_staged_open(&self, staged: &Path) {
        let hook = self.before_staged_open.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(staged);
        }
    }
}

/// 一进一出的测试闸门：`pass()` 到达并等放行；测试侧 `wait_arrived()` + `release()`。
///
/// 两个 `Semaphore` 而不是 `Notify`：`add_permits` 会**记住**许可，于是
/// "先放行后到达"也不会丢信号（`Notify::notify_waiters` 会）。
pub(super) struct TestGate {
    arrived: tokio::sync::Semaphore,
    released: tokio::sync::Semaphore,
}

impl TestGate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            arrived: tokio::sync::Semaphore::new(0),
            released: tokio::sync::Semaphore::new(0),
        })
    }

    pub(super) async fn pass(&self) {
        self.arrived.add_permits(1);
        let permit = self.released.acquire().await.expect("闸门未关闭");
        permit.forget();
    }

    pub(super) async fn wait_arrived(&self) {
        let permit = self.arrived.acquire().await.expect("闸门未关闭");
        permit.forget();
    }

    pub(super) fn release(&self) {
        self.released.add_permits(1);
    }
}

/// [`super::LoaderState::install_hook`] 能装的推进点（`#[cfg(test)]`）。
#[derive(Clone, Copy, Debug)]
pub(super) enum HookPoint {
    AfterParse,
    BeforeAdopt,
    /// `adopt` 的 `config_gate` 段内：**校验通过、写树之前**（持闸门、同步）。
    InsideAdoptGate,
}

/// **阻塞式**测试闸门：给"持 `config_gate`、不含 `.await`"的同步临界区用。
///
/// [`TestGate`] 只能在 `.await` 点停住；而 TOCTOU 的窗口（校验返回 → 写树）里没有
/// await 点，要在其中停住只能用阻塞原语：到达信号仍走 `Semaphore`（非阻塞，测试侧
/// 照旧 `.await`），放行则用 `Condvar` 唤醒被阻塞的工作线程。
pub(super) struct BlockGate {
    arrived: tokio::sync::Semaphore,
    released: Mutex<bool>,
    cond: Condvar,
}

impl BlockGate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            arrived: tokio::sync::Semaphore::new(0),
            released: Mutex::new(false),
            cond: Condvar::new(),
        })
    }

    /// 同步侧：报到后阻塞，直到测试放行（`release` 会记住已放行）。
    pub(super) fn pass(&self) {
        self.arrived.add_permits(1);
        let mut open = self.released.lock().unwrap();
        while !*open {
            open = self.cond.wait(open).unwrap();
        }
    }

    pub(super) async fn wait_arrived(&self) {
        let permit = self.arrived.acquire().await.expect("闸门未关闭");
        permit.forget();
    }

    pub(super) fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.cond.notify_all();
    }
}
