//! 运行时 `provide` / `inject` 形成的服务依赖环必须在建边时被拒绝，
//! 且挂载阶段封板后严禁运行期追加 `inject` / `optional_inject`。
//!
//! 声明级环由 loader 报告；这里覆盖的是两个静态声明依赖的 fiber 在上游提供者切换窗口
//! 发生动态延迟 `provide` 时形成的运行时环。若允许插入，卸载会变成“双方互相等待 settle”的死锁。

use cordis_core::{
    plugin_fn, App, Config, Ctx, Disposable, Dyn, FiberState, Inject, Level, PendingReason,
};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, Waker};
use std::time::Duration;
use tokio::sync::oneshot;

#[tokio::test]
async fn runtime_service_cycle_is_rejected_before_it_can_deadlock() {
    let app = App::new();
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = errors.clone();
    app.store
        .set_log_sink(Arc::new(move |level, _name, message| {
            if level == Level::Error && message.contains("运行时服务依赖环") {
                captured.lock().unwrap().push(message.to_string());
            }
        }));

    // P0 初始提供 cycle-x，使静态声明 inject(["cycle-x"]) 的 B 可以激活并提供 cycle-y；
    // 保留 provide 返回的 Disposable 句柄，模拟运行期撤回服务（先摘全局表、再通知依赖者卸载）。
    let p0_withdraw: Arc<Mutex<Option<Disposable>>> = Arc::new(Mutex::new(None));
    let p0_withdraw_capture = p0_withdraw.clone();
    let p0 = app
        .plugin(
            plugin_fn("cycle-p0", Inject::default(), move |ctx: Ctx, _cfg| {
                let p0_withdraw_capture = p0_withdraw_capture.clone();
                Box::pin(async move {
                    let handle = ctx.provide("cycle-x", Dyn::new(0u32))?;
                    *p0_withdraw_capture.lock().unwrap() = Some(handle);
                    Ok(())
                })
            }),
            Config::Null,
        )
        .await
        .unwrap();
    assert_eq!(p0.state(), FiberState::Active);

    // D0 同样依赖 cycle-x（且在 B 之前注册），其卸载屏障会拦住 P0 撤回服务的串行等待循环，
    // 使 B 的异步卸载任务尚未被轮询，因此 B 与 A 仍处于 Active 且保留 A -> B 依赖边。
    let (d0_tx, d0_rx) = oneshot::channel::<()>();
    let d0_rx = Arc::new(Mutex::new(Some(d0_rx)));
    let d0 = app
        .plugin(
            plugin_fn(
                "cycle-d0",
                Inject::of(&["cycle-x"]),
                move |ctx: Ctx, _cfg| {
                    let d0_rx = d0_rx.clone();
                    Box::pin(async move {
                        ctx.effect(move |_| {
                            let rx = d0_rx.lock().unwrap().take();
                            Disposable::new(move || {
                                Box::pin(async move {
                                    if let Some(rx) = rx {
                                        let _ = rx.await;
                                    }
                                })
                            })
                        });
                        Ok(())
                    })
                },
            ),
            Config::Null,
        )
        .await
        .unwrap();
    assert_eq!(d0.state(), FiberState::Active);

    // B 静态声明依赖 cycle-x，激活后提供 cycle-y。
    let b = app
        .plugin(
            plugin_fn("cycle-b", Inject::of(&["cycle-x"]), |ctx: Ctx, _cfg| {
                Box::pin(async move {
                    ctx.provide("cycle-y", Dyn::new(2u32))?;
                    Ok(())
                })
            }),
            Config::Null,
        )
        .await
        .unwrap();
    assert_eq!(b.state(), FiberState::Active);

    // A 静态声明依赖 cycle-y：形成 A -> B -> P0 链，且保存 A 的 ctx 供切换窗口动态 provide。
    let a_ctx_slot: Arc<Mutex<Option<Ctx>>> = Arc::new(Mutex::new(None));
    let a_ctx_capture = a_ctx_slot.clone();
    let a = app
        .plugin(
            plugin_fn(
                "cycle-a",
                Inject::of(&["cycle-y"]),
                move |ctx: Ctx, _cfg| {
                    let a_ctx_capture = a_ctx_capture.clone();
                    Box::pin(async move {
                        *a_ctx_capture.lock().unwrap() = Some(ctx);
                        Ok(())
                    })
                },
            ),
            Config::Null,
        )
        .await
        .unwrap();
    assert_eq!(a.state(), FiberState::Active);

    // 推进 P0 撤回服务的第一步：全局表里的 cycle-x 被立刻摘除，等待循环先停在 D0 的卸载屏障上；
    // 此时 B 尚未开始卸载（仍为 Active），A 也仍为 Active 且保留 A -> B 依赖边。
    let withdraw_handle = p0_withdraw.lock().unwrap().take().expect("provide handle");
    let mut withdraw_fut = Box::pin(withdraw_handle.run());
    let mut cx = TaskContext::from_waker(Waker::noop());
    assert!(
        matches!(withdraw_fut.as_mut().poll(&mut cx), Poll::Pending),
        "P0 撤回服务必须等待依赖者 D0 卸载，首次 poll 应为 Pending"
    );
    assert_eq!(b.state(), FiberState::Active);
    assert!(a.dep("cycle-y").is_some());

    // 就在该切换窗口内，仍持有 A -> B 边的 Active A 动态提供 cycle-x：
    // B 收到 notify 执行 check_impl("cycle-x")，试图建立 B -> A 边，与既有 A -> B 成环而被拒绝。
    let a_ctx = a_ctx_slot.lock().unwrap().clone().expect("A ctx");
    a_ctx
        .provide("cycle-x", Dyn::new(1u32))
        .expect("cycle-x 已被 P0 摘除，A 可以合法提供");
    b.check_impl("cycle-x");

    assert!(
        b.dep("cycle-x").is_none(),
        "形成环的依赖边必须被拒绝，而不是插入后等待死锁"
    );
    let errors = errors.lock().unwrap().clone();
    assert!(
        errors
            .iter()
            .any(|message| message.contains("cycle-b") && message.contains("cycle-x")),
        "必须留下可定位的环诊断：{errors:?}"
    );
    let pending = b.pending_injects();
    assert!(
        pending
            .iter()
            .any(|item| item.key == "cycle-x" && item.reason == PendingReason::Cycle),
        "环拒绝必须出现在 Pending 诊断里：{pending:?}"
    );

    // 放行并等待收敛：拒绝成环边后 D0 / B / A / P0 均必须在超时内无死锁收敛。
    let _ = d0_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), withdraw_fut)
        .await
        .expect("P0 撤回不得死锁");
    tokio::time::timeout(Duration::from_secs(2), b.settle())
        .await
        .expect("拒绝环后 B 的卸载不得死锁");
    tokio::time::timeout(Duration::from_secs(2), a.settle())
        .await
        .expect("B 卸载后 A 也必须能收敛");
    assert_ne!(b.state(), FiberState::Active);
    assert_ne!(a.state(), FiberState::Active);

    tokio::time::timeout(Duration::from_secs(2), d0.dispose())
        .await
        .expect("D0 dispose 不得死锁");
    tokio::time::timeout(Duration::from_secs(2), b.dispose())
        .await
        .expect("B dispose 不得死锁");
    tokio::time::timeout(Duration::from_secs(2), a.dispose())
        .await
        .expect("A dispose 不得死锁");
    tokio::time::timeout(Duration::from_secs(2), p0.dispose())
        .await
        .expect("P0 dispose 不得死锁");
}

#[tokio::test]
async fn post_mount_add_inject_and_optional_inject_are_hard_rejected() {
    let app = App::new();
    let fiber = app
        .plugin(
            plugin_fn("sealed", Inject::default(), |_ctx: Ctx, _cfg| {
                Box::pin(async { Ok(()) })
            }),
            Config::Null,
        )
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);

    let err_req = fiber
        .add_inject("late-req")
        .expect_err("挂载封板后禁止运行期追加必需 inject");
    assert!(err_req.contains("封闭"), "{err_req}");
    assert!(!fiber.declares_inject("late-req"));

    let err_opt = fiber
        .add_optional_inject("late-opt")
        .expect_err("挂载封板后禁止运行期追加可选 inject");
    assert!(err_opt.contains("封闭"), "{err_opt}");
    assert!(!fiber.declares_optional_inject("late-opt"));
}
