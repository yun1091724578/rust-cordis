use super::registry::{registry, settle_inline, Dispatched, Registry};
use super::volatile::apply_volatile;
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

/// 造一个"宿主函数表"，`size` 与尾追加字段可调，用来模拟不同新旧的宿主。
fn host_with(size: u32, require: Option<CtxRequireFn>, set: Option<CtxSetFn>) -> &'static HostApi {
    Box::leak(Box::new(HostApi {
        abi_version: crate::ABI_VERSION,
        size,
        ctx_require: require,
        ctx_set: set,
        error_format: crate::ERROR_FORMAT_V1,
        ..HostApi::default()
    }))
}

#[test]
fn desc_slot_catches_builder_panics_instead_of_crossing_the_c_abi() {
    let slot = DescSlot::new();
    let desc = slot.get_or_init_catching(|| panic!("invalid schema"));
    assert!(desc.is_null(), "构造 panic 必须降级为空描述表");
}

unsafe extern "C" fn dummy_require(_: u64, _: Blob, out: *mut Out) -> i32 {
    (*out).write(b"{\"value\":42}")
}

unsafe extern "C" fn dummy_set(_: u64, _: Blob, _: Blob, out: *mut Out) -> i32 {
    (*out).write(b"")
}

/// M1/M2：ABI v2 的尾追加字段（#12–#17）在**截断宿主**（size 只到 v1
/// 边界，即 `ctx_isolate` 之前）上必须逐字段降级成「宿主不支持」的可读错误
/// ——copy-on-attach（M0）已保证截断之外的字段是零初始化 `None`，
/// 这里的职责只是把 `None` 变成一条人能读懂的消息，而不是 unwrap 或静默。
#[test]
fn abi_isolate_degrades_on_a_truncated_host_api() {
    // 截断到 v1 边界：ctx_isolate 起的 6 个字段全部探测不到。
    let ctx = Ctx {
        host: host_with(
            std::mem::offset_of!(HostApi, ctx_isolate) as u32,
            None,
            None,
        ),
        handle: 1,
        owner: 1,
    };
    let error = ctx
        .isolate("svc", "")
        .expect_err("截断宿主上 isolate 必须报不支持");
    assert!(error.contains("宿主不支持 ctx_isolate"), "{error}");
    let error = ctx
        .intercept("svc", Json::Null)
        .expect_err("截断宿主上 intercept 必须报不支持");
    assert!(error.contains("宿主不支持 ctx_intercept"), "{error}");
    let error = ctx
        .use_child("child", Json::Null)
        .expect_err("截断宿主上 use 必须报不支持");
    assert!(error.contains("宿主不支持 ctx_use"), "{error}");
    let error = ctx.dispose(1).expect_err("截断宿主上 dispose 必须报不支持");
    assert!(error.contains("宿主不支持 ctx_dispose"), "{error}");
    let error = ctx
        .dispose_self()
        .expect_err("截断宿主上 dispose_self 必须报不支持");
    assert!(error.contains("宿主不支持 ctx_dispose_self"), "{error}");
    // M2（#17）：fulfill 在截断之外 ⇒ 同一条降级路径。
    let error = ctx
        .fulfill(7, Json::Null)
        .expect_err("截断宿主上 fulfill 必须报不支持");
    assert!(error.contains("宿主不支持 ctx_fulfill"), "{error}");
    // M2b/M2c（#18/#19）：next / abort 同理。
    let error = ctx
        .next(7, Vec::new(), |_| {})
        .expect_err("截断宿主上 next 必须报不支持");
    assert!(error.contains("宿主不支持 ctx_next"), "{error}");
    let error = ctx.abort(7).expect_err("截断宿主上 abort 必须报不支持");
    assert!(error.contains("宿主不支持 ctx_abort"), "{error}");

    // 全量 size 但字段为 None（宿主支持位关闭）：同一条可读错误——
    // "字段存在"与"宿主提供"是两件事，但插件侧的可观察行为一致。
    let ctx = Ctx {
        host: host_with(std::mem::size_of::<HostApi>() as u32, None, None),
        handle: 1,
        owner: 1,
    };
    let error = ctx
        .isolate("svc", "")
        .expect_err("None 字段同样必须报不支持");
    assert!(error.contains("宿主不支持 ctx_isolate"), "{error}");
}

/// M2-1/M2-2：`ctx_require` 与 `ctx_set` 都是 `HostApi` 的**尾追加**字段——
/// 旧宿主（`size` 不含对应字段）必须逐字段优雅降级成"宿主不支持"，
/// 而不是越界读到垃圾。**"中间代"宿主（有 require、没 set）也必须工作**，
/// 这正是逐字段探测与"整体版本号"的区别。
#[test]
fn tail_appended_apis_degrade_gracefully_on_older_hosts() {
    // ① size 止步于 ctx_require 之前：两个都不可用。
    let ctx = Ctx {
        host: host_with(
            std::mem::offset_of!(HostApi, ctx_require) as u32,
            Some(dummy_require),
            Some(dummy_set),
        ),
        handle: 1,
        owner: 1,
    };
    let error = ctx.require("svc").expect_err("旧宿主上必须报不支持");
    assert!(error.contains("宿主不支持 ctx_require"), "{error}");
    let error = ctx
        .set("svc", Json::Null)
        .expect_err("旧宿主上必须报不支持");
    assert!(error.contains("宿主不支持 ctx_set"), "{error}");

    // ② "中间代"宿主：size 只覆盖到 ctx_require。
    let ctx = Ctx {
        host: host_with(
            std::mem::offset_of!(HostApi, ctx_set) as u32,
            Some(dummy_require),
            Some(dummy_set),
        ),
        handle: 1,
        owner: 1,
    };
    assert!(ctx.require("svc").is_ok(), "require 在中间代宿主上必须可用");
    let error = ctx
        .set("svc", Json::Null)
        .expect_err("set 在中间代宿主上必须报不支持");
    assert!(error.contains("宿主不支持 ctx_set"), "{error}");

    // ③ 完整 size 的宿主：两个字段都可探测。
    let ctx = Ctx {
        host: host_with(
            std::mem::size_of::<HostApi>() as u32,
            Some(dummy_require),
            Some(dummy_set),
        ),
        handle: 1,
        owner: 1,
    };
    assert!(
        ctx.require_fn().is_some(),
        "完整 size 的宿主必须能探测到 ctx_require"
    );
    assert!(ctx.require("svc").is_ok(), "探针应当拿到 dummy 应答");
    assert!(
        ctx.set_fn().is_some(),
        "完整 size 的宿主必须能探测到 ctx_set"
    );
    assert!(ctx.set("svc", Json::Null).is_ok(), "set 应当成功");
}

/// 调一次 `call`，把 `(状态码, 正文)` 取出来。
unsafe fn invoke(
    call: unsafe extern "C" fn(u64, u32, Blob, Blob, *mut Out) -> i32,
    op: u32,
    payload: &str,
) -> (i32, String) {
    let mut buffer = [0u8; 512];
    let mut out = Out {
        ptr: buffer.as_mut_ptr(),
        cap: buffer.len(),
        len: 0,
    };
    let status = call(1, op, Blob::new(payload.as_bytes()), Blob::EMPTY, &mut out);
    (
        status,
        String::from_utf8_lossy(&buffer[..out.len]).into_owned(),
    )
}

fn callback_input() -> CallbackInput {
    CallbackInput {
        kind: CallbackKind::Event,
        event: "test".into(),
        method: None,
        args: Vec::new(),
        dispatch_id: 1,
        meta: None,
    }
}

fn callback_value(id: u64) -> Json {
    match registry()
        .dispatch(id, callback_input())
        .expect("回调应当成功")
    {
        Dispatched::Value(value) => value,
        Dispatched::Pending => panic!("测试回调不应挂起"),
    }
}

/// 回调表不能在执行用户代码时被持有：监听器里 `ctx.on(...)` 会再次登记
/// 同一张表。用**本测试私有的 Registry** 做判据，避免其他并行测试的短暂
/// 占锁被误判成实现回归。
#[test]
fn callback_tables_are_released_before_user_code_runs() {
    let table = Arc::new(Registry::default());

    let weak = Arc::downgrade(&table);
    let handler: Handler = Arc::new(move |_input: CallbackInput| {
        let table = weak.upgrade().ok_or("registry 已释放")?;
        if table.handlers.try_lock().is_err() {
            return Err("handlers 表在回调执行期间仍被持有".into());
        }
        let nested: Handler = Arc::new(|_input: CallbackInput| Ok(Json::Null));
        table.register_handler_for(0xA1, nested);
        Ok(Json::Null)
    });
    let id = table.register_handler_for(0xA1, handler);
    assert!(matches!(
        table.dispatch(id, callback_input()),
        Ok(Dispatched::Value(Json::Null))
    ));

    let weak = Arc::downgrade(&table);
    let mut iface: HashMap<String, AsyncIfaceFn> = HashMap::new();
    iface.insert(
        "go".into(),
        Arc::new(move |_args: Json, _meta: Option<Json>, _dispatch_id: u64| {
            let table = weak.upgrade().ok_or("registry 已释放")?;
            if table.async_ifaces.try_lock().is_err() {
                return Err("async_ifaces 表在方法执行期间仍被持有".into());
            }
            Ok(AsyncReply::Reply(Json::Null))
        }),
    );
    let id = table.register_async_iface_for(0xA2, iface);
    let input = CallbackInput {
        kind: CallbackKind::Iface,
        event: "test".into(),
        method: Some("go".into()),
        ..callback_input()
    };
    assert!(matches!(
        table.dispatch(id, input),
        Ok(Dispatched::Value(Json::Null))
    ));

    let weak = Arc::downgrade(&table);
    let handler: AsyncHandler = Arc::new(move |_args, _dispatch_id| {
        let table = weak.upgrade().ok_or("registry 已释放")?;
        if table.async_handlers.try_lock().is_err() {
            return Err("async_handlers 表在回调执行期间仍被持有".into());
        }
        Ok(AsyncReply::Reply(Json::Null))
    });
    let id = table.register_async_handler_for(0xA3, handler);
    assert!(matches!(
        table.dispatch(id, callback_input()),
        Ok(Dispatched::Value(Json::Null))
    ));
}

/// volatile 副本按**实例句柄**隔离：挂载第二个实例不能改掉第一个实例读到的值。
#[test]
fn volatile_values_are_scoped_by_instance() {
    apply_volatile(
        0xB1,
        &serde_json::json!({ "paths": [{ "path": "data", "value": 1 }] }),
    )
    .expect("实例 1 播种");
    apply_volatile(
        0xB2,
        &serde_json::json!({ "paths": [{ "path": "data", "value": 2 }] }),
    )
    .expect("实例 2 播种");

    let first: Handler = Arc::new(|_input| Ok(volatile("data").unwrap_or(Json::Null)));
    let second: Handler = Arc::new(|_input| Ok(volatile("data").unwrap_or(Json::Null)));
    let first = registry().register_handler_for(0xB1, first);
    let second = registry().register_handler_for(0xB2, second);

    assert_eq!(
        callback_value(first),
        serde_json::json!(1),
        "实例 1 必须读到自己那份值"
    );
    assert_eq!(
        callback_value(second),
        serde_json::json!(2),
        "实例 2 读到自己那份值"
    );
    assert_eq!(
        callback_value(first),
        serde_json::json!(1),
        "实例 2 的初始化不得覆盖实例 1"
    );

    // 同步快速路径的续延不经过 `dispatch`，也必须处在同一实例作用域里。
    apply_volatile(
        0xB3,
        &serde_json::json!({ "paths": [{ "path": "data", "value": 3 }] }),
    )
    .expect("实例 3 播种");
    let seen = Arc::new(Mutex::new(None));
    let seen_in = seen.clone();
    let continuation = registry().register_text_continuation_for(
        0xB3,
        Box::new(move |_result| {
            *seen_in.lock().unwrap() = volatile("data");
        }),
    );
    registry().complete(continuation, &serde_json::json!({ "result": null }));
    assert_eq!(
        *seen.lock().unwrap(),
        Some(serde_json::json!(3)),
        "内联续延也要读到实例 3 的值"
    );
}

/// **M5-1**：插件用户代码的 panic 必须在 `call` **之内**被截住。
///
/// `call` 是 `extern "C"` 边界，而 Rust 的 "C" ABI 是**不可展开**的：
/// panic 一旦试图跨过它，进程直接 abort——宿主连一条可读诊断都拿不到。
/// 这正是"任意第三方插件都能拖垮进程"的后半条路（前半条是延迟回调里的裸指针）。
///
/// 三条 panic 路径（apply / 回调 / 清理）必须放进**同一个** `#[test]`：
/// `HOST` 与 `APPLY` 都是 `OnceLock`，一个动态库进程内只装一次。
#[test]
fn plugin_panics_become_status_err_at_the_abi_boundary() {
    unsafe { attach(host_with(std::mem::size_of::<HostApi>() as u32, None, None)) };

    let desc = build_plugin("panicky", &[], |_ctx: &Ctx, config: Json| {
        if config
            .get("boom")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            panic!("apply 内爆了");
        }
        Ok(())
    });
    let call = unsafe { (*desc).call };

    // ① apply：插件体里 panic。
    let payload = serde_json::json!({ "boom": true }).to_string();
    let (status, text) = unsafe { invoke(call, OP_APPLY, &payload) };
    assert_eq!(
        status, STATUS_ERR,
        "apply 的 panic 必须转成 STATUS_ERR，而不是 abort：{text}"
    );
    assert!(text.contains("apply"), "消息要能定位到阶段：{text}");
    assert!(text.contains("panic"), "消息要说明发生了什么：{text}");
    let structured = crate::ErrorPayload::from_json(&text).expect("panic 应产生结构化载荷");
    assert_eq!(structured.code, "panic");
    assert_eq!(structured.category, "lifecycle");

    // ② 回调（OP_CALLBACK）：监听器体里 panic。
    let handler: Handler = Arc::new(|_input: CallbackInput| panic!("监听器内爆了"));
    let id = registry().register_handler_for(0, handler);
    let payload = serde_json::json!({
        "kind": "event",
        "id": id,
        "event": "boom",
        "args": [],
    })
    .to_string();
    let (status, text) = unsafe { invoke(call, OP_CALLBACK, &payload) };
    assert_eq!(
        status, STATUS_ERR,
        "回调的 panic 必须转成 STATUS_ERR，而不是 abort：{text}"
    );
    assert!(text.contains("回调"), "消息要能定位到阶段：{text}");
    let structured = crate::ErrorPayload::from_json(&text).expect("回调 panic 应产生结构化载荷");
    assert_eq!(structured.code, "panic");

    // ③ 清理（OP_CLEANUP）：cleanup 体里 panic。
    let id = registry().register_cleanup_for(0, Box::new(|| panic!("清理内爆了")));
    let payload = serde_json::json!({ "id": id }).to_string();
    let (status, text) = unsafe { invoke(call, OP_CLEANUP, &payload) };
    assert_eq!(
        status, STATUS_ERR,
        "清理的 panic 必须转成 STATUS_ERR，而不是 abort：{text}"
    );
    assert!(text.contains("清理"), "消息要能定位到阶段：{text}");
    let structured = crate::ErrorPayload::from_json(&text).expect("清理 panic 应产生结构化载荷");
    assert_eq!(structured.code, "panic");
}

unsafe extern "C" fn reject_on(_: u64, _: Blob, _: u64, out: *mut Out) -> i32 {
    (*out).write(b"instance is closed");
    STATUS_ERR
}

unsafe extern "C" fn reject_effect(_: u64, _: u64, out: *mut Out) -> i32 {
    (*out).write(b"instance is closed");
    STATUS_ERR
}

unsafe extern "C" fn reject_iface(_: u64, _: Blob, _: u32, _: Blob, _: u64, out: *mut Out) -> i32 {
    (*out).write(b"instance is closed");
    STATUS_ERR
}

/// 一个"实例已卸载"的宿主：所有注册函数都返回 `STATUS_ERR`。
fn rejecting_host() -> &'static HostApi {
    Box::leak(Box::new(HostApi {
        abi_version: crate::ABI_VERSION,
        size: std::mem::size_of::<HostApi>() as u32,
        ctx_on: Some(reject_on),
        ctx_effect: Some(reject_effect),
        ctx_provide_iface: Some(reject_iface),
        error_format: crate::ERROR_FORMAT_V1,
        ..HostApi::default()
    }))
}

/// 回调析构可能重入 SDK；回收时不能还持有任何回调表锁。
///
/// 用 `try_lock` 而不是真的阻塞：旧实现会在 `forget` 的锁内丢弃 `Handler`，
/// 这个析构探针会看到 `WouldBlock`，测试直接失败而不是挂死 CI。
#[test]
fn callback_cleanup_drops_outside_registry_locks() {
    use std::sync::atomic::AtomicBool;

    struct ReenterOnDrop {
        table: Arc<Registry>,
        saw_locked: Arc<AtomicBool>,
    }

    impl Drop for ReenterOnDrop {
        fn drop(&mut self) {
            if self.table.handlers.try_lock().is_err() {
                self.saw_locked.store(true, Ordering::SeqCst);
            }
        }
    }

    let table = Arc::new(Registry::default());
    let saw_locked = Arc::new(AtomicBool::new(false));
    let probe = Arc::new(ReenterOnDrop {
        table: table.clone(),
        saw_locked: saw_locked.clone(),
    });
    let handler: Handler = Arc::new(move |_input: CallbackInput| {
        let _ = &probe;
        Ok(Json::Null)
    });
    table.register_handler_for(0xCC, handler);

    table.dispose_owner(0xCC);

    assert!(
        !saw_locked.load(Ordering::SeqCst),
        "回调析构发生在 Registry 锁内：重入注册/注销会死锁"
    );
    assert!(table.handlers.lock().unwrap().is_empty());
    assert!(table.owners.lock().unwrap().is_empty());
}

/// 注册失败必须回滚**已经放进全局回调表**的闭包。
///
/// 失效实例不会再收到 `OP_DISPOSE`；不回滚的话，每次失败的
/// `ctx.on`/`on_async`/`provide_iface`/`effect` 都会永久保留一份捕获对象。
#[test]
fn failed_registrations_release_the_callbacks_they_registered() {
    let ctx = Ctx::from_host(rejecting_host(), 0xDEAD_BEEF);

    let retained = Arc::new(());
    let weak = Arc::downgrade(&retained);
    for _ in 0..100 {
        let captured = retained.clone();
        let result = ctx.on("event", move |_args| {
            let _ = &captured;
            Ok(Json::Null)
        });
        assert!(result.is_err(), "宿主拒绝时 ctx.on 必须报错");
    }
    drop(retained);
    assert!(weak.upgrade().is_none(), "失败的 ctx.on 保留了捕获对象");

    let retained = Arc::new(());
    let weak = Arc::downgrade(&retained);
    for _ in 0..100 {
        let captured = retained.clone();
        let result = ctx.on_async("event", move |_args, _dispatch| {
            let _ = &captured;
            Ok(AsyncReply::Reply(Json::Null))
        });
        assert!(result.is_err(), "宿主拒绝时 ctx.on_async 必须报错");
    }
    drop(retained);
    assert!(
        weak.upgrade().is_none(),
        "失败的 ctx.on_async 保留了捕获对象"
    );

    let retained = Arc::new(());
    let weak = Arc::downgrade(&retained);
    for _ in 0..100 {
        let captured = retained.clone();
        let method: IfaceFn = Arc::new(move |_args, _meta| {
            let _ = &captured;
            Ok(Json::Null)
        });
        let result = ctx.provide_iface("svc", 1, vec![("go", method)]);
        assert!(result.is_err(), "宿主拒绝时 provide_iface 必须报错");
    }
    drop(retained);
    assert!(
        weak.upgrade().is_none(),
        "失败的 provide_iface 保留了方法表"
    );

    let retained = Arc::new(());
    let weak = Arc::downgrade(&retained);
    for _ in 0..100 {
        let captured = retained.clone();
        let result = ctx.effect(move || {
            let _ = &captured;
        });
        assert!(result.is_err(), "宿主拒绝时 ctx.effect 必须报错");
    }
    drop(retained);
    assert!(weak.upgrade().is_none(), "失败的 ctx.effect 保留了清理闭包");
}

#[test]
fn structured_error_is_used_when_the_host_supports_it() {
    let mut buffer = vec![0u8; 4096];
    let mut out = Out {
        ptr: buffer.as_mut_ptr(),
        cap: buffer.len(),
        len: 0,
    };
    let status = unsafe {
        write_error(
            &mut out,
            crate::ERROR_FORMAT_V1,
            "boom",
            "E_BOOM",
            "business",
        )
    };
    assert_eq!(status, STATUS_ERR);
    buffer.truncate(out.len);
    let decoded = crate::ErrorPayload::from_json(&String::from_utf8(buffer).unwrap())
        .expect("支持能力的宿主必须收到结构化载荷");
    assert_eq!(decoded.error, "boom");
    assert_eq!(decoded.code, "E_BOOM");
    assert_eq!(decoded.category, "business");
}

#[test]
fn text_only_host_gets_plain_text() {
    let mut buffer = vec![0u8; 4096];
    let mut out = Out {
        ptr: buffer.as_mut_ptr(),
        cap: buffer.len(),
        len: 0,
    };
    let status = unsafe { write_error(&mut out, 0, "boom", "E_BOOM", "business") };
    assert_eq!(status, STATUS_ERR);
    buffer.truncate(out.len);
    assert_eq!(String::from_utf8(buffer).unwrap(), "boom");
}

#[test]
fn structured_error_falls_back_to_text_when_it_does_not_fit() {
    let mut buffer = vec![0u8; 64];
    let mut out = Out {
        ptr: buffer.as_mut_ptr(),
        cap: buffer.len(),
        len: 0,
    };
    let status = unsafe {
        write_error(
            &mut out,
            crate::ERROR_FORMAT_V1,
            "boom",
            "E_BOOM",
            "business",
        )
    };
    assert_eq!(status, STATUS_ERR, "结构放不下也必须保留消息");
    buffer.truncate(out.len);
    assert_eq!(String::from_utf8(buffer).unwrap(), "boom");
}

#[test]
fn message_larger_than_out_is_truncated() {
    let mut buffer = vec![0u8; 8];
    let mut out = Out {
        ptr: buffer.as_mut_ptr(),
        cap: buffer.len(),
        len: 0,
    };
    let status = unsafe {
        write_error(
            &mut out,
            crate::ERROR_FORMAT_V1,
            "abcdefghij",
            "E_BOOM",
            "business",
        )
    };
    assert_eq!(status, STATUS_ERR);
    assert!(out.len <= 8, "out.len 不得超过 cap：{}", out.len);
    buffer.truncate(out.len);
    assert_eq!(String::from_utf8(buffer).unwrap(), "abcde…");
}

#[test]
fn chinese_message_truncates_on_a_char_boundary_with_marker() {
    let mut buffer = vec![0u8; 8];
    let mut out = Out {
        ptr: buffer.as_mut_ptr(),
        cap: buffer.len(),
        len: 0,
    };
    let status = unsafe {
        write_error(
            &mut out,
            crate::ERROR_FORMAT_V1,
            "中文错误",
            "E_BOOM",
            "business",
        )
    };
    assert_eq!(status, STATUS_ERR);
    assert!(out.len <= 8, "out.len 不得超过 cap：{}", out.len);
    buffer.truncate(out.len);
    let text = String::from_utf8(buffer).expect("截断后必须仍是合法 UTF-8");
    assert!(text.ends_with('…'), "必须有截断标记：{text}");
    assert!(text.len() <= 8, "截断后长度：{}", text.len());
}

#[test]
fn tiny_buffer_is_bounded_and_not_a_nul_string() {
    let mut buffer = vec![0u8; 2];
    let mut out = Out {
        ptr: buffer.as_mut_ptr(),
        cap: buffer.len(),
        len: 0,
    };
    let status = unsafe {
        write_error(
            &mut out,
            crate::ERROR_FORMAT_V1,
            "中文",
            "E_BOOM",
            "business",
        )
    };
    assert_eq!(status, STATUS_ERR);
    assert!(out.len <= 2, "out.len 不得超过 cap：{}", out.len);
    buffer.truncate(out.len);
    assert_eq!(String::from_utf8(buffer).unwrap(), "");
}

#[test]
fn twenty_k_message_is_truncated_to_the_incoming_cap() {
    let message = "x".repeat(20_000);
    let mut buffer = vec![0u8; 16 * 1024];
    let mut out = Out {
        ptr: buffer.as_mut_ptr(),
        cap: buffer.len(),
        len: 0,
    };
    let status = unsafe {
        write_error(
            &mut out,
            crate::ERROR_FORMAT_V1,
            &message,
            "E_BOOM",
            "business",
        )
    };
    assert_eq!(status, STATUS_ERR);
    assert!(out.len <= 16 * 1024, "out.len 不得超过 cap：{}", out.len);
    buffer.truncate(out.len);
    let text = String::from_utf8(buffer).unwrap();
    assert!(text.ends_with('…'), "必须带截断标记");
    assert!(!text.contains('\0'), "不得出现 NUL 串");
}

static REQ_CODE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

unsafe extern "C" fn coded_require(_: u64, _: Blob, out: *mut Out) -> i32 {
    use std::sync::atomic::Ordering;
    let code = if REQ_CODE.fetch_add(1, Ordering::SeqCst) == 0 {
        "E_ONE"
    } else {
        "E_TWO"
    };
    let payload = crate::ErrorPayload::new("same message")
        .with_code(code)
        .to_json();
    (*out).write(payload.as_bytes());
    STATUS_ERR
}

#[test]
fn require_detailed_distinguishes_codes_with_the_same_message() {
    use std::sync::atomic::Ordering;
    REQ_CODE.store(0, Ordering::SeqCst);
    let host = host_with(
        std::mem::size_of::<HostApi>() as u32,
        Some(coded_require),
        None,
    );
    let ctx = Ctx {
        host,
        handle: 0,
        owner: 0,
    };

    let first = ctx.require_detailed("svc").unwrap_err();
    let second = ctx.require_detailed("svc").unwrap_err();
    assert_eq!(first.error, second.error, "消息必须保持相同");
    assert_ne!(first.code, second.code, "调用者必须能靠 code 区分");
    assert_eq!(ctx.require("svc").unwrap_err(), "same message");
}

static SET_CODE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

unsafe extern "C" fn coded_set(_: u64, _: Blob, _: Blob, out: *mut Out) -> i32 {
    use std::sync::atomic::Ordering;
    let code = if SET_CODE.fetch_add(1, Ordering::SeqCst) == 0 {
        "E_SET_ONE"
    } else {
        "E_SET_TWO"
    };
    let payload = crate::ErrorPayload::new("same set message")
        .with_code(code)
        .to_json();
    (*out).write(payload.as_bytes());
    STATUS_ERR
}

#[test]
fn set_detailed_distinguishes_codes_with_the_same_message() {
    use std::sync::atomic::Ordering;
    SET_CODE.store(0, Ordering::SeqCst);
    let host = host_with(std::mem::size_of::<HostApi>() as u32, None, Some(coded_set));
    let ctx = Ctx {
        host,
        handle: 0,
        owner: 0,
    };

    let first = ctx.set_detailed("svc", Json::Null).unwrap_err();
    let second = ctx.set_detailed("svc", Json::Null).unwrap_err();
    assert_eq!(first.error, second.error, "消息必须保持相同");
    assert_ne!(first.code, second.code, "调用者必须能靠 code 区分");
    assert_eq!(ctx.set("svc", Json::Null).unwrap_err(), "same set message");
}

unsafe extern "C" fn over_cap_require(_: u64, _: Blob, out: *mut Out) -> i32 {
    (*out).len = 20_000;
    STATUS_ERR
}

#[test]
fn over_cap_host_output_is_bounded_and_readable() {
    let host = host_with(
        std::mem::size_of::<HostApi>() as u32,
        Some(over_cap_require),
        None,
    );
    let ctx = Ctx {
        host,
        handle: 0,
        owner: 0,
    };
    let error = ctx.require_detailed("svc").unwrap_err();
    assert_eq!(error.code, "host_protocol");
    assert!(
        error.error.contains("超过插件缓冲"),
        "必须给出有界诊断：{}",
        error.error
    );
}

unsafe extern "C" fn structured_require(_: u64, _: Blob, out: *mut Out) -> i32 {
    let payload = crate::ErrorPayload::new("clean")
        .with_code("E_HOST")
        .to_json();
    (*out).write(payload.as_bytes());
    STATUS_ERR
}

unsafe extern "C" fn plain_require(_: u64, _: Blob, out: *mut Out) -> i32 {
    (*out).write(b"clean");
    STATUS_ERR
}

static TOO_SMALL_READ_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static TOO_SMALL_WRITE_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

unsafe extern "C" fn too_small_once(_: u64, _: Blob, out: *mut Out) -> i32 {
    let call = TOO_SMALL_READ_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if call == 0 {
        (*out).len = 32 * 1024;
        STATUS_TOO_SMALL
    } else {
        (*out).write(b"{\"value\":42}")
    }
}

unsafe extern "C" fn too_small_never(_: u64, _: Blob, _: Blob, out: *mut Out) -> i32 {
    TOO_SMALL_WRITE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    (*out).len = 32 * 1024;
    STATUS_TOO_SMALL
}

static TOO_SMALL_HUGE_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// 宿主申报一个荒唐的长度并永远报 TOO_SMALL（插件侧的镜像边界）。
unsafe extern "C" fn too_small_huge(_: u64, _: Blob, out: *mut Out) -> i32 {
    TOO_SMALL_HUGE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    (*out).len = usize::MAX;
    STATUS_TOO_SMALL
}

/// 1.5 MiB 的业务载荷：**不是**协议错误，必须扩容读回。
const LARGE_RESPONSE: usize = 3 * 512 * 1024;

static LARGE_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 第一次申报 1.5 MiB（16 KiB 缓冲放不下），第二次真的写出来。
unsafe extern "C" fn large_require(_: u64, _: Blob, out: *mut Out) -> i32 {
    let call = LARGE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if call == 0 {
        (*out).len = LARGE_RESPONSE;
        return STATUS_TOO_SMALL;
    }
    let body = "a".repeat(LARGE_RESPONSE - 12);
    (*out).write(format!("{{\"value\":\"{body}\"}}").as_bytes())
}

#[test]
fn retry_cap_only_rejects_out_of_range_lengths() {
    // 与原来的 `out.len.max(cap * 2)` 逐字对齐：申报比"翻倍"小时取翻倍。
    assert_eq!(retry_cap(0, 16 * 1024), Ok(32 * 1024));
    assert_eq!(retry_cap(32 * 1024, 16 * 1024), Ok(32 * 1024));
    // 业务载荷没有 1 MiB 之类的上限：大值照常给长度，由可失败分配收场。
    assert_eq!(retry_cap(LARGE_RESPONSE, 16 * 1024), Ok(LARGE_RESPONSE));
    assert_eq!(retry_cap(8 * 1024 * 1024, 16 * 1024), Ok(8 * 1024 * 1024));
    // 翻倍不能溢出（长度可以接近 isize::MAX）。
    assert_eq!(
        retry_cap(isize::MAX as usize, isize::MAX as usize),
        Ok(isize::MAX as usize)
    );
    assert!(
        retry_cap(isize::MAX as usize + 1, 16 * 1024).is_err(),
        "isize::MAX 之上也要被拒（真实 OOM 会 abort）"
    );
    assert!(
        retry_cap(usize::MAX, 16 * 1024).is_err(),
        "usize::MAX 必须被拒"
    );
}

#[test]
fn absurd_retry_claims_are_rejected_before_allocating() {
    use std::sync::atomic::Ordering;

    TOO_SMALL_HUGE_CALLS.store(0, Ordering::SeqCst);
    let host = host_with(
        std::mem::size_of::<HostApi>() as u32,
        Some(too_small_huge),
        None,
    );
    let ctx = Ctx {
        host,
        handle: 0,
        owner: 0,
    };
    let err = ctx.require_detailed("svc").unwrap_err();
    assert_eq!(err.code, "host_too_small");
    assert!(
        err.error.contains("isize::MAX"),
        "越界申报必须说清原因：{}",
        err.error
    );
    assert_eq!(
        TOO_SMALL_HUGE_CALLS.load(Ordering::SeqCst),
        1,
        "越界时不得再调一次（不分配）"
    );
}

/// >1 MiB 的响应（业务服务值就是这么来的）必须扩容读回，而不是被判成超限。
#[test]
fn a_response_over_one_mib_is_retried_and_returned_whole() {
    use std::sync::atomic::Ordering;

    LARGE_CALLS.store(0, Ordering::SeqCst);
    let host = host_with(
        std::mem::size_of::<HostApi>() as u32,
        Some(large_require),
        None,
    );
    let ctx = Ctx {
        host,
        handle: 0,
        owner: 0,
    };
    let value = ctx.require("svc").expect("大响应必须读回");
    assert_eq!(
        value.as_str().map(str::len),
        Some(LARGE_RESPONSE - 12),
        "必须拿回完整内容，而不是被截断/拒读"
    );
    assert_eq!(
        LARGE_CALLS.load(Ordering::SeqCst),
        2,
        "扩容后应恰好重试一次"
    );
}

unsafe extern "C" fn reject_stream_push(_: u64, _: u64, _: Blob, _: u64, out: *mut Out) -> i32 {
    (*out).write("宿主容量上限：maxOutstandingCreditsPerStream".as_bytes());
    STATUS_ERR
}

/// 宿主拒绝一次流式推送（容量上限 / 协议错误）时，`on_credit` 永远不会被调用：
/// 刚登记进全局回调表的续延必须撤销，否则"每次重推换一个新 id"会让回调表
/// 无限增长——与 `failed_registrations_release_the_callbacks_they_registered`
/// 同一条纪律。
#[test]
fn a_rejected_stream_push_releases_the_credit_callback() {
    let host = Box::leak(Box::new(HostApi {
        abi_version: crate::ABI_VERSION,
        size: std::mem::size_of::<HostApi>() as u32,
        ctx_stream_push: Some(reject_stream_push),
        ..HostApi::default()
    }));
    let ctx = Ctx::from_host(host, 0xBEEF);

    let retained = Arc::new(());
    let weak = Arc::downgrade(&retained);
    for _ in 0..16 {
        let captured = retained.clone();
        let result = ctx.stream_push(1, Json::Null, move |_credit| {
            let _ = &captured;
        });
        assert!(result.is_err(), "宿主拒绝时必须报错");
    }
    drop(retained);
    assert!(
        weak.upgrade().is_none(),
        "被拒的 stream_push 保留了 on_credit 闭包（每次重推都会多留一份）"
    );
}

#[test]
fn structured_host_errors_are_decoded() {
    let host = host_with(
        std::mem::size_of::<HostApi>() as u32,
        Some(structured_require),
        None,
    );
    assert_eq!(
        host.error_format(),
        crate::ERROR_FORMAT_V1,
        "测试宿主必须探测到能力位"
    );
    let ctx = Ctx {
        host,
        handle: 0,
        owner: 0,
    };
    assert_eq!(ctx.require("svc").unwrap_err(), "clean");
}

#[test]
fn text_host_errors_survive_without_capability() {
    // 旧宿主桩：截断 HostApi.size 到 error_format 之前，模拟能力位 0；
    // 这不是真实旧宿主进程，四格文档中必须标注为“桩”。
    let cap = std::mem::offset_of!(HostApi, error_format) as u32;
    let host = host_with(cap, Some(structured_require), None);
    let ctx = Ctx {
        host,
        handle: 0,
        owner: 0,
    };
    let err = ctx.require("svc").unwrap_err();
    assert!(
        err.contains("\"error\":\"clean\""),
        "没有能力位时不得私自解析结构：{err}"
    );
}

#[test]
fn too_small_retries_only_the_read_path() {
    use std::sync::atomic::Ordering;

    TOO_SMALL_READ_CALLS.store(0, Ordering::SeqCst);
    TOO_SMALL_WRITE_CALLS.store(0, Ordering::SeqCst);
    let host = host_with(
        std::mem::size_of::<HostApi>() as u32,
        Some(too_small_once),
        Some(too_small_never),
    );
    let ctx = Ctx {
        host,
        handle: 0,
        owner: 0,
    };

    assert_eq!(ctx.require("svc").unwrap(), serde_json::json!(42));
    assert_eq!(
        TOO_SMALL_READ_CALLS.load(Ordering::SeqCst),
        2,
        "只读路径应在 TOO_SMALL 后扩容重试一次"
    );

    let err = ctx.set_detailed("svc", Json::Null).unwrap_err();
    assert_eq!(err.code, "host_too_small");
    assert_eq!(
        TOO_SMALL_WRITE_CALLS.load(Ordering::SeqCst),
        1,
        "写路径不得重放"
    );
}

#[test]
fn text_host_errors_use_unknown_code_and_category() {
    let cap = std::mem::offset_of!(HostApi, error_format) as u32;
    let host = host_with(cap, Some(plain_require), None);
    let ctx = Ctx {
        host,
        handle: 0,
        owner: 0,
    };
    let err = ctx.require_detailed("svc").unwrap_err();
    assert_eq!(err.error, "clean");
    assert_eq!(err.code, "unknown");
    assert_eq!(err.category, "unknown");
}

#[test]
fn malformed_inline_response_is_not_a_success() {
    let (tx, rx) = std::sync::mpsc::channel::<Result<Json, String>>();
    let id = registry().register_text_continuation_for(
        0xBAD,
        Box::new(move |result| {
            let _ = tx.send(result);
        }),
    );
    settle_inline(id, b"not-json");
    let message = rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("续延必须被结算")
        .expect_err("非法内联响应不能被当成成功");
    assert!(message.contains("不是合法 JSON"), "{message}");
}

#[test]
fn non_object_inline_response_is_not_a_success() {
    let (tx, rx) = std::sync::mpsc::channel::<Result<Json, String>>();
    let id = registry().register_text_continuation_for(
        0xBAE,
        Box::new(move |result| {
            let _ = tx.send(result);
        }),
    );
    settle_inline(id, b"[]");
    let message = rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("续延必须被结算")
        .expect_err("非对象内联响应不能被当成成功");
    assert!(message.contains("不是 JSON 对象"), "{message}");
}

#[test]
fn non_string_error_field_is_not_a_success() {
    let (tx, rx) = std::sync::mpsc::channel::<Result<Json, String>>();
    let id = registry().register_text_continuation_for(
        0xBAF,
        Box::new(move |result| {
            let _ = tx.send(result);
        }),
    );
    registry().complete(id, &serde_json::json!({ "error": 42 }));
    let message = rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("续延必须被结算")
        .expect_err("非字符串 error 不能被当成成功");
    assert!(message.contains("不是字符串"), "{message}");
}

#[test]
fn non_object_callback_payload_is_not_a_success() {
    let (tx, rx) = std::sync::mpsc::channel::<Result<Json, String>>();
    let id = registry().register_text_continuation_for(
        0xBB1,
        Box::new(move |result| {
            let _ = tx.send(result);
        }),
    );
    registry().complete(id, &Json::Null);
    let message = rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("续延必须被结算")
        .expect_err("非对象回调载荷不能被当成成功");
    assert!(message.contains("不是 JSON 对象"), "{message}");
}

#[test]
fn detailed_continuation_preserves_error_siblings() {
    let seen = Arc::new(Mutex::new(None));
    let seen_in = seen.clone();
    let id = registry().register_detailed_continuation_for(
        0xBB2,
        Box::new(move |result| {
            *seen_in.lock().unwrap() = Some(result);
        }),
    );
    registry().complete(
        id,
        &serde_json::json!({
            "error": "clean",
            "code": "E_CLEAN",
            "category": "business",
            "certainty": "reported",
            "retry": "never",
            "detail": { "field": "x" }
        }),
    );
    let error = seen
        .lock()
        .unwrap()
        .take()
        .expect("续延必须被结算")
        .expect_err("错误载荷必须保留为 Err");
    assert_eq!(error.error, "clean");
    assert_eq!(error.code, "E_CLEAN");
    assert_eq!(error.category, "business");
    assert_eq!(error.certainty, "reported");
    assert_eq!(error.retry, "never");
    assert_eq!(error.detail, serde_json::json!({ "field": "x" }));
}

#[test]
fn text_continuation_still_reads_only_the_error_string() {
    let seen = Arc::new(Mutex::new(None));
    let seen_in = seen.clone();
    let id = registry().register_text_continuation_for(
        0xBB3,
        Box::new(move |result| {
            *seen_in.lock().unwrap() = Some(result);
        }),
    );
    registry().complete(
        id,
        &serde_json::json!({
            "error": "clean",
            "code": "E_CLEAN",
            "category": "business"
        }),
    );
    assert_eq!(
        seen.lock().unwrap().take().expect("续延必须被结算"),
        Err("clean".to_string()),
        "旧字符串入口保持兼容，只读取 error"
    );
}

unsafe extern "C" fn malformed_dispatch(_: u64, _: Blob, _: Blob, _: u64, out: *mut Out) -> i32 {
    (*out).write(b"not-json");
    STATUS_OK
}

fn dispatch_host() -> &'static HostApi {
    Box::leak(Box::new(HostApi {
        abi_version: crate::ABI_VERSION,
        size: std::mem::size_of::<HostApi>() as u32,
        ctx_dispatch: Some(malformed_dispatch),
        error_format: crate::ERROR_FORMAT_V1,
        ..HostApi::default()
    }))
}

#[test]
fn dispatch_settles_text_continuation_on_malformed_inline_json() {
    let ctx = Ctx {
        host: dispatch_host(),
        handle: 0xD15,
        owner: 0xD15,
    };
    let (tx, rx) = std::sync::mpsc::channel::<Result<Json, String>>();
    let error = ctx
        .dispatch("evt", "emit", Vec::new(), move |result| {
            let _ = tx.send(result);
        })
        .expect_err("非法内联响应必须让 dispatch 返回错误");
    assert!(
        error.contains("invalid") || error.contains("expected"),
        "{error}"
    );
    let callback = rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("续延必须被结算，不能只 forget");
    let message = callback.expect_err("on_done 必须收到错误");
    assert!(message.contains("不是合法 JSON"), "{message}");
}

#[test]
fn dispatch_settles_detailed_continuation_on_malformed_inline_json() {
    let ctx = Ctx {
        host: dispatch_host(),
        handle: 0xD16,
        owner: 0xD16,
    };
    let seen = Arc::new(Mutex::new(None));
    let seen_in = seen.clone();
    ctx.dispatch_detailed("evt", "emit", Vec::new(), move |result| {
        *seen_in.lock().unwrap() = Some(result);
    })
    .expect_err("非法内联响应必须让 dispatch_detailed 返回错误");
    let error = seen
        .lock()
        .unwrap()
        .take()
        .expect("detailed 续延必须被结算")
        .expect_err("必须交付错误载荷");
    assert!(error.error.contains("不是合法 JSON"), "{error:?}");
}

static NEXT_CB: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn capture_next(_: u64, _: u64, _: Blob, on_done: u64, out: *mut Out) -> i32 {
    NEXT_CB.store(on_done, Ordering::SeqCst);
    (*out).write(b"");
    STATUS_OK
}

#[test]
fn next_detailed_delivers_a_structured_error_payload() {
    NEXT_CB.store(0, Ordering::SeqCst);
    let host = Box::leak(Box::new(HostApi {
        abi_version: crate::ABI_VERSION,
        size: std::mem::size_of::<HostApi>() as u32,
        ctx_next: Some(capture_next),
        error_format: crate::ERROR_FORMAT_V1,
        ..HostApi::default()
    }));
    let ctx = Ctx {
        host,
        handle: 0xD17,
        owner: 0xD17,
    };
    let seen = Arc::new(Mutex::new(None));
    let seen_in = seen.clone();
    ctx.next_detailed(7, Vec::new(), move |result| {
        *seen_in.lock().unwrap() = Some(result);
    })
    .expect("宿主接受 next 后应返回 Ok");
    let cb = NEXT_CB.load(Ordering::SeqCst);
    assert_ne!(cb, 0, "fake 宿主必须拿到续延 id");
    registry().complete(
        cb,
        &serde_json::json!({
            "error": "downstream failed",
            "code": "E_DOWNSTREAM",
            "category": "business",
            "certainty": "reported"
        }),
    );
    let error = seen
        .lock()
        .unwrap()
        .take()
        .expect("detailed 续延必须被结算")
        .expect_err("必须交付错误载荷");
    assert_eq!(error.code, "E_DOWNSTREAM");
    assert_eq!(error.category, "business");
    assert_eq!(error.certainty, "reported");
}

#[test]
fn pending_inline_response_keeps_the_continuation() {
    let (tx, rx) = std::sync::mpsc::channel::<Result<Json, String>>();
    let id = registry().register_text_continuation_for(
        0xBB0,
        Box::new(move |result| {
            let _ = tx.send(result);
        }),
    );
    settle_inline(id, br#"{"pending":true}"#);
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(20))
            .is_err(),
        "pending 响应必须等 OP_CALLBACK，而不是提前结算"
    );
    registry().forget(id);
}

#[test]
fn stream_fail_payload_uses_structured_json_when_host_supports_it() {
    static CAPTURED_STRUCTURED: Mutex<Option<String>> = Mutex::new(None);
    static TEXT_CALLED: Mutex<bool> = Mutex::new(false);
    unsafe extern "C" fn capture_text(_: u64, _: u64, _: Blob, _: *mut Out) -> i32 {
        *TEXT_CALLED.lock().unwrap() = true;
        STATUS_OK
    }
    unsafe extern "C" fn capture_structured(_: u64, _: u64, reason: Blob, _: *mut Out) -> i32 {
        *CAPTURED_STRUCTURED.lock().unwrap() =
            Some(String::from_utf8_lossy(reason.as_bytes()).into_owned());
        STATUS_OK
    }
    *TEXT_CALLED.lock().unwrap() = false;
    let host = Box::leak(Box::new(HostApi {
        abi_version: crate::ABI_VERSION,
        size: std::mem::size_of::<HostApi>() as u32,
        ctx_stream_fail: Some(capture_text),
        ctx_stream_fail_payload: Some(capture_structured),
        error_format: crate::ERROR_FORMAT_V1,
        ..HostApi::default()
    }));
    let ctx = Ctx {
        host,
        handle: 1,
        owner: 1,
    };
    let payload = crate::ErrorPayload::new("rate limited")
        .with_code("provider.rate_limited")
        .with_category("business")
        .with_certainty("reported")
        .with_retry("safe")
        .with_detail(serde_json::json!({ "status": 429 }));

    ctx.stream_fail_payload(99, &payload)
        .expect("提供 ctx_stream_fail_payload 的宿主上必须成功");
    assert!(
        !*TEXT_CALLED.lock().unwrap(),
        "新宿主应走 ctx_stream_fail_payload，而非纯文本 ctx_stream_fail"
    );
    let wire = CAPTURED_STRUCTURED
        .lock()
        .unwrap()
        .take()
        .expect("宿主必须收到线格式载荷");
    let decoded = crate::ErrorPayload::from_json(&wire)
        .expect("支持独立流错误能力的宿主必须收到可解析的 ErrorPayload JSON");
    assert_eq!(decoded, payload);
}

#[test]
fn stream_fail_payload_degrades_to_plain_text_for_legacy_host() {
    static CAPTURED: Mutex<Option<String>> = Mutex::new(None);
    unsafe extern "C" fn capture_fail(_: u64, _: u64, reason: Blob, _: *mut Out) -> i32 {
        *CAPTURED.lock().unwrap() = Some(String::from_utf8_lossy(reason.as_bytes()).into_owned());
        STATUS_OK
    }
    // 精确模拟 0.1.5 宿主：已经声明 ERROR_FORMAT_V1，但 size 截断在
    // ctx_stream_fail_payload 之前（没有该独立流错误入口）。
    let host_0_1_5_size = std::mem::offset_of!(HostApi, ctx_stream_fail_payload) as u32;
    let host = Box::leak(Box::new(HostApi {
        abi_version: crate::ABI_VERSION,
        size: host_0_1_5_size,
        ctx_stream_fail: Some(capture_fail),
        ctx_stream_fail_payload: Some(capture_fail),
        error_format: crate::ERROR_FORMAT_V1,
        ..HostApi::default()
    }));
    let ctx = Ctx {
        host,
        handle: 1,
        owner: 1,
    };
    let payload = crate::ErrorPayload::new("plain human error")
        .with_code("provider.rate_limited")
        .with_category("business");

    ctx.stream_fail_payload(99, &payload)
        .expect("0.1.5 宿主降级路径必须成功");
    let wire = CAPTURED
        .lock()
        .unwrap()
        .take()
        .expect("0.1.5 宿主必须收到纯文本错误");
    assert_eq!(
        wire, "plain human error",
        "0.1.5 宿主即使声明 ERROR_FORMAT_V1，也必须收到纯文本而非 JSON"
    );
}

#[test]
fn r2_p3_dispose_owner_and_apply_failure_survive_panicking_closure_drop() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("boom in closure drop");
        }
    }
    struct MarkOnDrop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for MarkOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    // Case 1: dispose_owner_on_apply_failure with a panicking handler Drop must still drop
    // all other non-cleanup handlers AND mark `failed_apply_owners` when a cleanup exists.
    let owner1 = 0x5EED_0001u64;
    let dropped_a = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dropped_b = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard_panic = PanicOnDrop;
    let _h_panic = registry().register_handler_for(
        owner1,
        Arc::new(move |_| {
            let _keep = &guard_panic;
            Ok(Json::Null)
        }),
    );
    let mark_a = MarkOnDrop(dropped_a.clone());
    let _h_a = registry().register_handler_for(
        owner1,
        Arc::new(move |_| {
            let _keep = &mark_a;
            Ok(Json::Null)
        }),
    );
    let mark_b = MarkOnDrop(dropped_b.clone());
    let _h_b = registry().register_handler_for(
        owner1,
        Arc::new(move |_| {
            let _keep = &mark_b;
            Ok(Json::Null)
        }),
    );
    let cleanup_id = registry().register_cleanup_for(owner1, Box::new(|| {}));
    seed_volatile(owner1, &serde_json::json!({ "k": 1 }));

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        registry().dispose_owner_on_apply_failure(owner1)
    }));
    assert!(
        res.is_ok(),
        "dispose_owner_on_apply_failure 不得因单个回调 Drop panic 而中断展开"
    );
    assert!(!res.unwrap(), "仍有待运行的 cleanup，必须返回 false");
    assert!(
        dropped_a.load(Ordering::SeqCst) && dropped_b.load(Ordering::SeqCst),
        "其余非 cleanup 回调必须全部被 drop"
    );
    assert!(
        registry()
            .failed_apply_owners
            .lock()
            .unwrap()
            .contains(&owner1),
        "failed_apply_owners 必须登记 owner1"
    );
    // Clean up owner1's remaining cleanup + volatile.
    registry().forget(cleanup_id);
    registry()
        .failed_apply_owners
        .lock()
        .unwrap()
        .remove(&owner1);
    forget_volatile(owner1);

    // Case 2: dispose_owner with a panicking handler Drop must still drop all remaining handlers.
    let owner2 = 0x5EED_0002u64;
    let dropped_c = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dropped_d = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard_panic2 = PanicOnDrop;
    let _h_panic2 = registry().register_handler_for(
        owner2,
        Arc::new(move |_| {
            let _keep = &guard_panic2;
            Ok(Json::Null)
        }),
    );
    let mark_c = MarkOnDrop(dropped_c.clone());
    let _h_c = registry().register_handler_for(
        owner2,
        Arc::new(move |_| {
            let _keep = &mark_c;
            Ok(Json::Null)
        }),
    );
    let mark_d = MarkOnDrop(dropped_d.clone());
    let _h_d = registry().register_handler_for(
        owner2,
        Arc::new(move |_| {
            let _keep = &mark_d;
            Ok(Json::Null)
        }),
    );

    let res2 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        registry().dispose_owner(owner2);
    }));
    assert!(
        res2.is_ok(),
        "dispose_owner 不得因单个回调 Drop panic 而中止其余清理"
    );
    assert!(
        dropped_c.load(Ordering::SeqCst) && dropped_d.load(Ordering::SeqCst),
        "dispose_owner 必须释放剩余全部回调"
    );
}

#[test]
fn r3_p1_dispatch_rejects_malformed_blob_and_plugin_desc_handles_null() {
    assert!(unsafe { crate::PluginDesc::field_at::<u32>(std::ptr::null(), 0) }.is_none());

    let mut buf = [0u8; 256];
    let mut out = Out {
        ptr: buf.as_mut_ptr(),
        cap: buf.len(),
        len: 0,
    };
    let bad_blobs = [
        Blob {
            ptr: std::ptr::null(),
            len: 16,
        },
        Blob {
            ptr: b"x".as_ptr(),
            len: (isize::MAX as usize) + 1,
        },
    ];
    let dummy_host: &'static HostApi = Box::leak(Box::new(unsafe { std::mem::zeroed() }));
    for bad in bad_blobs {
        assert!(unsafe { bad.try_as_bytes() }.is_err());
        for op in [
            crate::OP_APPLY,
            crate::OP_CALLBACK,
            crate::OP_VOLATILE_APPLY,
            crate::OP_CLEANUP,
        ] {
            out.len = 0;
            let rc = unsafe { dispatch(dummy_host, 1, op, bad, &mut out) };
            assert_eq!(rc, crate::STATUS_ERR);
            let msg = std::str::from_utf8(&buf[..out.len]).unwrap_or("");
            assert!(
                msg.contains("Blob"),
                "op {op} 遇到畸形 Blob 必须显式按 Blob 校验拒绝，实际: {msg}"
            );
        }
    }
}
