//! M2c：取消令牌（内核侧接缝）——`CancelToken` 经 `Call.cancel` 到达**原生** handler。
//!
//! 契约（D3）：
//! - 带令牌的派发（`Store::dispatch_cancellable`）：每个 handler 的 `Call.cancel`
//!   是 `Some(token)`，handler 可以 `token.cancelled().await` 挂住；
//! - 不带令牌的派发：`Call.cancel` 是 `None`（对照面——把"没取消"与"取消不了"分开）；
//! - `cancel()` 幂等；`cancelled()` 在已取消时立即返回。

use cordis_core::{App, CancelToken, Dyn, ExternValue, Mode, Ret};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

#[tokio::test]
async fn cancel_token_is_visible_to_native_handlers_via_call() {
    let app = App::new();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    // ① 对照面：普通派发 ⇒ `Call.cancel` 必须是 None。
    {
        let seen = seen.clone();
        app.root.on("plain", move |call| {
            let seen = seen.clone();
            Box::pin(async move {
                seen.lock()
                    .unwrap()
                    .push(format!("plain:{}", call.cancel.is_none()));
                None
            })
        });
    }

    // ② 带令牌的派发：handler 先报"开跑"，再 await 取消。
    let (started_tx, started_rx) = oneshot::channel::<()>();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    {
        let seen = seen.clone();
        let started_tx = started_tx.clone();
        app.root.on("cancellable", move |call| {
            let seen = seen.clone();
            let started_tx = started_tx.clone();
            Box::pin(async move {
                let token = call
                    .cancel
                    .clone()
                    .expect("带令牌的派发必须把令牌交给 handler");
                seen.lock()
                    .unwrap()
                    .push(format!("started:{}", token.is_cancelled()));
                if let Some(tx) = started_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                token.cancelled().await;
                seen.lock()
                    .unwrap()
                    .push(format!("cancelled:{}", token.is_cancelled()));
                Some(Dyn::new(ExternValue(json!("observed"))))
            })
        });
    }

    let plain = app.root.bail("plain", vec![]).await;
    assert!(plain.is_none(), "对照组只是观察，不产生 bail 值");

    let token = CancelToken::new();
    assert!(!token.is_cancelled(), "新令牌必须是未取消的");
    let future: cordis_core::BoxFuture<Ret> = app.store.dispatch_cancellable(
        Mode::Bail,
        "cancellable",
        &app.root,
        vec![],
        None,
        None,
        Some(token.clone()),
    );
    let task = tokio::spawn(future);

    started_rx
        .await
        .expect("handler 必须开跑（先注册再取消，避免竞态）");
    assert!(!token.is_cancelled(), "取消之前令牌必须是未取消的");

    token.cancel();
    token.cancel(); // 幂等：第二次是无害空操作
    assert!(token.is_cancelled());
    // 已取消之后 `cancelled()` 立即就绪（不给调用方留一个永远挂住的 await）。
    tokio::time::timeout(Duration::from_secs(1), token.cancelled())
        .await
        .expect("已取消的令牌必须立即唤醒等待者");

    let ret = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("派发必须在时限内结算")
        .expect("派发任务不得 panic");
    let observed = ret
        .and_then(|value| value.downcast::<ExternValue>())
        .map(|value| value.0.clone());
    assert_eq!(
        observed,
        Some(json!("observed")),
        "handler 在取消后照常返回自己的值"
    );

    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![
            "plain:true".to_string(),
            "started:false".into(),
            "cancelled:true".into(),
        ],
        "令牌可见性 / 取消前后的状态必须逐字符合契约：{seen:?}"
    );
}

#[tokio::test]
async fn cancel_token_child_link_all_and_pruning_semantics() {
    let pre = CancelToken::already_cancelled();
    assert!(pre.is_cancelled());
    tokio::time::timeout(Duration::from_millis(100), pre.cancelled())
        .await
        .expect("already_cancelled must resolve immediately");

    // Child cancels with parent; cancelling child does not cancel parent.
    let parent = CancelToken::new();
    let c1 = parent.child();
    let c2 = parent.child();
    c1.cancel();
    assert!(c1.is_cancelled());
    assert!(!parent.is_cancelled());
    assert!(!c2.is_cancelled());

    parent.cancel();
    assert!(c2.is_cancelled());
    assert!(
        parent.child().is_cancelled(),
        "child created from cancelled parent must be immediately cancelled"
    );

    // link_all combines multiple parents into one token without leaking dropped children.
    let p_a = CancelToken::new();
    let p_b = CancelToken::new();
    let p_c = CancelToken::new();
    for _ in 0..512 {
        let ephemeral = CancelToken::link_all([&p_a, &p_b, &p_c]);
        assert!(!ephemeral.is_cancelled());
    }
    let live = CancelToken::link_all([&p_a, &p_b, &p_c]);
    assert!(!live.is_cancelled());
    let waiter = tokio::spawn({
        let live = live.clone();
        async move {
            live.cancelled().await;
            live.is_cancelled()
        }
    });
    tokio::task::yield_now().await;
    p_b.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("linked waiter must wake")
            .unwrap(),
        "cancelling any parent must cancel combined token"
    );
    assert!(!p_a.is_cancelled());
    assert!(!p_c.is_cancelled());
}

#[tokio::test]
async fn generation_cancel_token_and_effect_handle_detach_and_app_drop() {
    use cordis_core::{plugin_fn, Config, Ctx, Disposable, Inject};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let app = App::new();
    let root_fiber = app.root_fiber();
    let baseline = root_fiber.effect_count();

    // 1. EffectHandle::detach removes effect synchronously without running disposer.
    let ran = Arc::new(AtomicBool::new(false));
    for _ in 0..64 {
        let ran_in = ran.clone();
        let handle = root_fiber
            .try_effect_handle(move |_| {
                Disposable::sync(move || {
                    ran_in.store(true, Ordering::SeqCst);
                })
            })
            .expect("register effect handle");
        assert_eq!(root_fiber.effect_count(), baseline + 1);
        handle.detach();
        assert_eq!(root_fiber.effect_count(), baseline);
    }
    assert!(
        !ran.load(Ordering::SeqCst),
        "detach must not invoke disposer"
    );

    // 2. Fiber::generation_cancel_token cancels on restart and refreshes for next generation.
    let tokens: Arc<Mutex<Vec<CancelToken>>> = Arc::new(Mutex::new(Vec::new()));
    let tokens_in = tokens.clone();
    let plugin = plugin_fn("gen-probe", Inject::default(), move |ctx: Ctx, _cfg| {
        let tokens_in = tokens_in.clone();
        Box::pin(async move {
            tokens_in
                .lock()
                .unwrap()
                .push(ctx.generation_cancel_token());
            Ok(())
        })
    });
    let fiber = app.plugin(plugin, Config::Null).await.unwrap();
    let gen1 = tokens.lock().unwrap()[0].clone();
    assert!(!gen1.is_cancelled());
    assert_eq!(
        fiber.effect_count(),
        0,
        "generation_cancel_token must not add entries to fiber.disposables"
    );

    fiber.restart().await.unwrap();
    assert!(
        gen1.is_cancelled(),
        "gen1 token must cancel when fiber restarts"
    );
    let gen2 = tokens.lock().unwrap()[1].clone();
    assert!(!gen2.is_cancelled(), "gen2 token must be fresh and active");

    fiber.dispose().await;
    assert!(gen2.is_cancelled(), "gen2 token must cancel on dispose");
    assert!(
        fiber.generation_cancel_token().is_cancelled(),
        "disposed fiber must return already-cancelled token"
    );

    // 3. Dropping App without close() cancels root generation token and scoped native tasks.
    let task_cancelled = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = oneshot::channel::<()>();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let root_gen = {
        let ephemeral_app = App::new();
        let tok = ephemeral_app.root.generation_cancel_token();
        let entered_tx = Mutex::new(Some(entered_tx));
        let done_tx = Mutex::new(Some(done_tx));
        let task_cancelled = task_cancelled.clone();
        ephemeral_app
            .root
            .spawn_scoped(move |scope_cancel| async move {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                scope_cancel.cancelled().await;
                task_cancelled.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = done_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            })
            .expect("spawn_scoped");
        entered_rx.await.unwrap();
        tok
        // ephemeral_app drops here without close().await
    };
    assert!(
        root_gen.is_cancelled(),
        "App drop must cancel root generation token"
    );
    tokio::time::timeout(Duration::from_secs(1), done_rx)
        .await
        .expect("App drop must cancel orphaned scoped native task")
        .unwrap();
    assert_eq!(task_cancelled.load(Ordering::SeqCst), 1);

    app.close().await;
}
