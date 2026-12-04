use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cordis_core::{
    current_call_id, current_correlation_id, plugin_fn, scope_correlation, App, BoxFuture,
    CallContext, CallInterceptor, CallInvocation, CancelToken, Config, Dyn, ErrorPayload,
    ExternService, Inject, InterceptDecision, Outcome, Result, StreamSink, TraceRecord, TraceSink,
};
use serde_json::json;

#[derive(Default)]
struct RecordingSink {
    records: Mutex<Vec<TraceRecord>>,
}

impl TraceSink for RecordingSink {
    fn record(&self, record: TraceRecord) {
        self.records.lock().unwrap().push(record);
    }
}

impl RecordingSink {
    fn take(&self) -> Vec<TraceRecord> {
        std::mem::take(&mut *self.records.lock().unwrap())
    }
}

struct LeafService {
    calls: Arc<AtomicUsize>,
    seen_args: Arc<Mutex<Vec<Config>>>,
    seen_spans: Arc<Mutex<Vec<(u64, u64)>>>,
}

impl ExternService for LeafService {
    fn service(&self) -> &str {
        "leaf"
    }

    fn version(&self) -> u32 {
        1
    }

    fn methods(&self) -> Vec<String> {
        vec!["echo".to_string(), "fail".to_string(), "stream".to_string()]
    }

    fn trace_native_calls(&self) -> bool {
        true
    }

    fn is_async_stream(&self) -> bool {
        true
    }

    fn call(&self, ctx: CallContext, method: String, args: Config) -> BoxFuture<Result<Config>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_args.lock().unwrap().push(args.clone());
        self.seen_spans
            .lock()
            .unwrap()
            .push((ctx.call_id(), ctx.parent_call_id()));
        Box::pin(async move {
            if method == "fail" {
                return Err(Box::new(
                    ErrorPayload::new("leaf business failure")
                        .with_code("leaf.boom")
                        .with_category("business"),
                ) as cordis_core::Error);
            }
            Ok(json!({
                "ok": true,
                "args": args,
                "call_id": ctx.call_id(),
                "parent_call_id": ctx.parent_call_id(),
                "active_span": current_call_id(),
            }))
        })
    }

    fn call_stream(
        &self,
        ctx: CallContext,
        _method: String,
        args: Config,
        sink: StreamSink,
    ) -> BoxFuture<Result<()>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_args.lock().unwrap().push(args.clone());
        self.seen_spans
            .lock()
            .unwrap()
            .push((ctx.call_id(), ctx.parent_call_id()));
        Box::pin(async move {
            tokio::task::yield_now().await;
            let _ = sink.push(json!({ "args": args, "active_span": current_call_id() }));
            sink.close();
            Ok(())
        })
    }
}

struct MidService {
    ctx: cordis_core::Ctx,
}

impl ExternService for MidService {
    fn service(&self) -> &str {
        "mid"
    }

    fn version(&self) -> u32 {
        1
    }

    fn methods(&self) -> Vec<String> {
        vec!["forward".to_string(), "spawn_two".to_string()]
    }

    fn trace_native_calls(&self) -> bool {
        true
    }

    fn call(
        &self,
        _call_ctx: CallContext,
        method: String,
        args: Config,
    ) -> BoxFuture<Result<Config>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            if method == "spawn_two" {
                let (tx, rx1) = tokio::sync::oneshot::channel();
                let (tx2, rx2) = tokio::sync::oneshot::channel();
                let c1 = ctx.clone();
                let c2 = ctx.clone();
                ctx.spawn_scoped(move |_| async move {
                    let out = c1.call_iface("leaf", 1, "echo", json!({ "n": 1 })).await;
                    let _ = tx.send((out.is_ok(), current_correlation_id()));
                })
                .expect("spawn child 1");
                ctx.spawn_scoped(move |_| async move {
                    let out = c2.call_iface("leaf", 1, "echo", json!({ "n": 2 })).await;
                    let _ = tx2.send((out.is_ok(), current_correlation_id()));
                })
                .expect("spawn child 2");
                let r1 = rx1.await.unwrap();
                let r2 = rx2.await.unwrap();
                return Ok(json!({
                    "r1": r1.0,
                    "r2": r2.0,
                    "corr1": r1.1.as_deref(),
                    "corr2": r2.1.as_deref(),
                }));
            }
            ctx.call_iface("leaf", 1, "echo", args).await
        })
    }
}

struct RootService {
    ctx: cordis_core::Ctx,
}

impl ExternService for RootService {
    fn service(&self) -> &str {
        "root_svc"
    }

    fn version(&self) -> u32 {
        1
    }

    fn methods(&self) -> Vec<String> {
        vec!["entry".to_string(), "entry_stream".to_string()]
    }

    fn trace_native_calls(&self) -> bool {
        true
    }

    fn is_async_stream(&self) -> bool {
        true
    }

    fn call(
        &self,
        _call_ctx: CallContext,
        method: String,
        args: Config,
    ) -> BoxFuture<Result<Config>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let sub = if method == "entry" {
                "forward"
            } else {
                "spawn_two"
            };
            ctx.call_iface("mid", 1, sub, args).await
        })
    }

    fn call_stream(
        &self,
        _ctx: CallContext,
        _method: String,
        args: Config,
        sink: StreamSink,
    ) -> BoxFuture<Result<()>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            tokio::task::yield_now().await;
            let val = ctx.call_iface("leaf", 1, "echo", args).await?;
            let _ = sink.push(val);
            sink.close();
            Ok(())
        })
    }
}

#[tokio::test]
async fn t1_nested_and_spawn_scoped_calls_form_complete_span_tree() {
    let app = App::new();
    let sink = Arc::new(RecordingSink::default());
    assert!(app.set_trace_sink(sink.clone()));

    let calls = Arc::new(AtomicUsize::new(0));
    let seen_args = Arc::new(Mutex::new(Vec::new()));
    let seen_spans = Arc::new(Mutex::new(Vec::new()));

    let leaf_calls = Arc::clone(&calls);
    let leaf_args = Arc::clone(&seen_args);
    let leaf_spans = Arc::clone(&seen_spans);
    app.plugin(
        plugin_fn("leaf", Inject::default(), move |ctx, _| {
            let calls = Arc::clone(&leaf_calls);
            let seen_args = Arc::clone(&leaf_args);
            let seen_spans = Arc::clone(&leaf_spans);
            Box::pin(async move {
                let s = Arc::new(LeafService {
                    calls,
                    seen_args,
                    seen_spans,
                });
                ctx.provide("leaf", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    app.plugin(
        plugin_fn("mid", Inject::of(&["leaf"]), |ctx, _| {
            Box::pin(async move {
                let s = Arc::new(MidService { ctx: ctx.clone() });
                ctx.provide("mid", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    app.plugin(
        plugin_fn("root_svc", Inject::of(&["mid", "leaf"]), |ctx, _| {
            Box::pin(async move {
                let s = Arc::new(RootService { ctx: ctx.clone() });
                ctx.provide("root_svc", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    // 1. Nested T1 -> T1 -> T1 value call
    let res = app
        .root
        .call_iface("root_svc", 1, "entry", json!({ "k": 1 }))
        .await
        .unwrap();
    assert_eq!(res["ok"], true);

    let recs = sink.take();
    assert_eq!(recs.len(), 3, "expected 3 trace records: {recs:?}");
    let root_r = recs.iter().find(|r| &*r.name == "root_svc.entry").unwrap();
    let mid_r = recs.iter().find(|r| &*r.name == "mid.forward").unwrap();
    let leaf_r = recs.iter().find(|r| &*r.name == "leaf.echo").unwrap();
    assert_ne!(root_r.call_id, 0);
    assert_eq!(root_r.parent_call_id, 0);
    assert_eq!(mid_r.parent_call_id, root_r.call_id);
    assert_eq!(leaf_r.parent_call_id, mid_r.call_id);
    assert_ne!(root_r.call_id, mid_r.call_id);
    assert_ne!(mid_r.call_id, leaf_r.call_id);

    // 2. Parallel `Ctx::spawn_scoped` inherits both parent_call_id and correlation_id
    let scoped_out = scope_correlation(
        "sess-span-1",
        app.root.call_iface("mid", 1, "spawn_two", json!({})),
    )
    .await
    .unwrap();
    assert_eq!(scoped_out["r1"], true);
    assert_eq!(scoped_out["r2"], true);
    assert_eq!(scoped_out["corr1"], "sess-span-1");
    assert_eq!(scoped_out["corr2"], "sess-span-1");

    let recs2 = sink.take();
    assert_eq!(recs2.len(), 3);
    let mid_spawn = recs2.iter().find(|r| &*r.name == "mid.spawn_two").unwrap();
    let leaf_children: Vec<&TraceRecord> =
        recs2.iter().filter(|r| &*r.name == "leaf.echo").collect();
    assert_eq!(leaf_children.len(), 2);
    for child in leaf_children {
        assert_eq!(child.parent_call_id, mid_spawn.call_id);
        assert_eq!(child.correlation_id.as_deref(), Some("sess-span-1"));
    }

    // 3. Async stream call produces non-zero call_id and propagates parent_call_id into nested calls
    let mut stream = app
        .root
        .call_iface_stream("root_svc", 1, "entry_stream", json!({ "s": 2 }))
        .unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert!(stream.next().await.unwrap().is_none());
    assert_eq!(first["ok"], true);

    let recs3 = sink.take();
    assert_eq!(recs3.len(), 2);
    let s_root = recs3
        .iter()
        .find(|r| &*r.name == "root_svc.entry_stream")
        .unwrap();
    let s_leaf = recs3.iter().find(|r| &*r.name == "leaf.echo").unwrap();
    assert_ne!(s_root.call_id, 0);
    assert_eq!(s_root.parent_call_id, 0);
    assert_eq!(s_leaf.parent_call_id, s_root.call_id);

    app.close().await;
}

struct RewriteAndAuditInterceptor {
    name: &'static str,
    tag: &'static str,
    after_log: Arc<Mutex<Vec<(String, bool, bool)>>>,
}

impl CallInterceptor for RewriteAndAuditInterceptor {
    fn name(&self) -> &str {
        self.name
    }

    fn before_call(
        &self,
        _call: CallInvocation,
        mut args: Config,
        _cancel: CancelToken,
    ) -> BoxFuture<std::result::Result<InterceptDecision, ErrorPayload>> {
        let tag = self.tag;
        Box::pin(async move {
            tokio::task::yield_now().await;
            if let Some(obj) = args.as_object_mut() {
                obj.insert(tag.to_string(), json!(true));
            }
            Ok(InterceptDecision::AllowWithArgs(args))
        })
    }

    fn after_call(&self, call: &CallInvocation, outcome: &Outcome, _elapsed: Duration) {
        self.after_log.lock().unwrap().push((
            format!("{}.{}:{}", call.service, call.method, self.name),
            call.is_stream,
            matches!(outcome, Outcome::Ok),
        ));
    }
}

struct DenyOrPanicInterceptor {
    mode: &'static str,
}

impl CallInterceptor for DenyOrPanicInterceptor {
    fn name(&self) -> &str {
        "deny_or_panic"
    }

    fn before_call(
        &self,
        call: CallInvocation,
        _args: Config,
        _cancel: CancelToken,
    ) -> BoxFuture<std::result::Result<InterceptDecision, ErrorPayload>> {
        let mode = self.mode;
        Box::pin(async move {
            if mode == "async_panic" {
                tokio::task::yield_now().await;
                panic!("boom inside async poll");
            }
            if call.method.as_ref() == "echo" || call.method.as_ref() == "stream" {
                return Ok(InterceptDecision::Deny(
                    ErrorPayload::new("blocked by policy")
                        .with_code("policy.denied")
                        .with_category("business")
                        .with_certainty("not_executed"),
                ));
            }
            Ok(InterceptDecision::Allow)
        })
    }
}

#[tokio::test]
async fn call_interceptor_rewrites_denies_isolates_panics_and_covers_streams() {
    // Part A: Ordered async AllowWithArgs + reverse after_call on both value and stream
    let app = App::new();
    let sink = Arc::new(RecordingSink::default());
    app.set_trace_sink(sink.clone());

    let after_log = Arc::new(Mutex::new(Vec::new()));
    app.add_call_interceptor(Arc::new(RewriteAndAuditInterceptor {
        name: "i1",
        tag: "step1",
        after_log: Arc::clone(&after_log),
    }));
    app.add_call_interceptor(Arc::new(RewriteAndAuditInterceptor {
        name: "i2",
        tag: "step2",
        after_log: Arc::clone(&after_log),
    }));

    let calls = Arc::new(AtomicUsize::new(0));
    let seen_args = Arc::new(Mutex::new(Vec::new()));
    let seen_spans = Arc::new(Mutex::new(Vec::new()));
    let c_ref = Arc::clone(&calls);
    let a_ref = Arc::clone(&seen_args);
    let sp_ref = Arc::clone(&seen_spans);
    app.plugin(
        plugin_fn("leaf", Inject::default(), move |ctx, _| {
            let calls = Arc::clone(&c_ref);
            let seen_args = Arc::clone(&a_ref);
            let seen_spans = Arc::clone(&sp_ref);
            Box::pin(async move {
                let s = Arc::new(LeafService {
                    calls,
                    seen_args,
                    seen_spans,
                });
                ctx.provide("leaf", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    let v = app
        .root
        .call_iface("leaf", 1, "echo", json!({ "raw": 1 }))
        .await
        .unwrap();
    assert_eq!(v["args"]["step1"], true);
    assert_eq!(v["args"]["step2"], true);

    let mut s = app
        .root
        .call_iface_stream("leaf", 1, "stream", json!({ "raw": 2 }))
        .unwrap();
    let chunk = s.next().await.unwrap().unwrap();
    assert_eq!(chunk["args"]["step1"], true);
    assert_eq!(chunk["args"]["step2"], true);
    assert!(s.next().await.unwrap().is_none());

    let log = after_log.lock().unwrap().clone();
    assert_eq!(log.len(), 4);
    assert_eq!(log[0].0, "leaf.echo:i2");
    assert_eq!(log[1].0, "leaf.echo:i1");
    assert!(!log[0].1 && log[0].2);
    assert_eq!(log[2].0, "leaf.stream:i2");
    assert_eq!(log[3].0, "leaf.stream:i1");
    assert!(log[2].1 && log[2].2);
    app.close().await;

    // Part B: Deny short-circuits before provider on both value and stream
    let app2 = App::new();
    let sink2 = Arc::new(RecordingSink::default());
    app2.set_trace_sink(sink2.clone());
    app2.add_call_interceptor(Arc::new(DenyOrPanicInterceptor { mode: "deny" }));
    let calls2 = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&calls2);
    app2.plugin(
        plugin_fn("leaf", Inject::default(), move |ctx, _| {
            let calls = Arc::clone(&c2);
            Box::pin(async move {
                let s = Arc::new(LeafService {
                    calls,
                    seen_args: Arc::new(Mutex::new(Vec::new())),
                    seen_spans: Arc::new(Mutex::new(Vec::new())),
                });
                ctx.provide("leaf", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    let err = app2
        .root
        .call_iface("leaf", 1, "echo", json!({}))
        .await
        .unwrap_err();
    let payload = err.downcast_ref::<ErrorPayload>().expect("ErrorPayload");
    assert_eq!(payload.code, "policy.denied");
    assert_eq!(calls2.load(Ordering::SeqCst), 0);

    let s_err = match app2.root.call_iface_stream("leaf", 1, "stream", json!({})) {
        Ok(mut denied_stream) => denied_stream.next().await.unwrap_err(),
        Err(err) => err,
    };
    let s_payload = s_err.downcast_ref::<ErrorPayload>().expect("ErrorPayload");
    assert_eq!(s_payload.code, "policy.denied");
    assert_eq!(calls2.load(Ordering::SeqCst), 0);

    let recs = sink2.take();
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].outcome, Outcome::Err("policy.denied".into()));
    assert_eq!(recs[1].outcome, Outcome::Err("policy.denied".into()));
    app2.close().await;

    // Part C: Async panic inside before_call fails closed with `interceptor_panic`
    let app3 = App::new();
    app3.add_call_interceptor(Arc::new(DenyOrPanicInterceptor {
        mode: "async_panic",
    }));
    let calls3 = Arc::new(AtomicUsize::new(0));
    let c3 = Arc::clone(&calls3);
    app3.plugin(
        plugin_fn("leaf", Inject::default(), move |ctx, _| {
            let calls = Arc::clone(&c3);
            Box::pin(async move {
                let s = Arc::new(LeafService {
                    calls,
                    seen_args: Arc::new(Mutex::new(Vec::new())),
                    seen_spans: Arc::new(Mutex::new(Vec::new())),
                });
                ctx.provide("leaf", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();
    let p_err = app3
        .root
        .call_iface("leaf", 1, "echo", json!({}))
        .await
        .unwrap_err();
    let p_payload = p_err.downcast_ref::<ErrorPayload>().expect("ErrorPayload");
    assert_eq!(p_payload.code, "interceptor_panic");
    assert_eq!(p_payload.certainty, "not_executed");
    assert_eq!(calls3.load(Ordering::SeqCst), 0);
    app3.close().await;
}

#[tokio::test]
async fn before_call_respects_cancel_and_dropped_future_invokes_after_call() {
    struct HangingBeforeInterceptor {
        after_outcomes: Arc<Mutex<Vec<Outcome>>>,
    }
    impl CallInterceptor for HangingBeforeInterceptor {
        fn name(&self) -> &str {
            "hanging_before"
        }
        fn before_call(
            &self,
            _call: CallInvocation,
            _args: Config,
            _cancel: CancelToken,
        ) -> BoxFuture<std::result::Result<InterceptDecision, ErrorPayload>> {
            Box::pin(async {
                futures_util_or_pending().await;
                Ok(InterceptDecision::Allow)
            })
        }
        fn after_call(&self, _call: &CallInvocation, outcome: &Outcome, _elapsed: Duration) {
            self.after_outcomes.lock().unwrap().push(outcome.clone());
        }
    }

    async fn futures_util_or_pending() {
        std::future::pending::<()>().await
    }

    let app = App::new();
    let after_outcomes = Arc::new(Mutex::new(Vec::new()));
    app.add_call_interceptor(Arc::new(HangingBeforeInterceptor {
        after_outcomes: Arc::clone(&after_outcomes),
    }));

    let calls = Arc::new(AtomicUsize::new(0));
    let c_ref = Arc::clone(&calls);
    app.plugin(
        plugin_fn("leaf", Inject::default(), move |ctx, _| {
            let calls = Arc::clone(&c_ref);
            Box::pin(async move {
                let s = Arc::new(LeafService {
                    calls,
                    seen_args: Arc::new(Mutex::new(Vec::new())),
                    seen_spans: Arc::new(Mutex::new(Vec::new())),
                });
                ctx.provide("leaf", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    // 1. Explicit CancelToken settles hanging before_call immediately and fires after_call.
    let cancel = CancelToken::new();
    let c_trig = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        c_trig.cancel();
    });
    let err = tokio::time::timeout(
        Duration::from_millis(400),
        app.root.call_iface_with(
            "leaf",
            1,
            "echo",
            json!({}),
            cordis_core::CallOptions::new().with_cancel(cancel),
        ),
    )
    .await
    .expect("must not hang on before_call")
    .unwrap_err();
    let payload = err.downcast_ref::<ErrorPayload>().expect("ErrorPayload");
    assert_eq!(payload.code, "host_cancel");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 2. Dropping an in-flight value call future still invokes after_call via CallSettlementGuard.
    let _ = tokio::time::timeout(
        Duration::from_millis(30),
        app.root.call_iface("leaf", 1, "echo", json!({})),
    )
    .await
    .expect_err("must time out and drop future");

    let recorded = after_outcomes.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "both cancel & drop must fire after_call");
    assert_eq!(recorded[0], Outcome::Err("host_cancel".into()));
    assert_eq!(recorded[1], Outcome::Err("host_cancel".into()));
    app.close().await;
}

#[tokio::test]
async fn spawn_native_task_failure_records_lifecycle_unavailable_not_host_cancel() {
    struct YieldingAllowInterceptor {
        after_outcomes: Arc<Mutex<Vec<Outcome>>>,
    }
    impl CallInterceptor for YieldingAllowInterceptor {
        fn name(&self) -> &str {
            "yielding_allow"
        }
        fn before_call(
            &self,
            _call: CallInvocation,
            _args: Config,
            _cancel: CancelToken,
        ) -> BoxFuture<std::result::Result<InterceptDecision, ErrorPayload>> {
            Box::pin(async {
                tokio::task::yield_now().await;
                Ok(InterceptDecision::Allow)
            })
        }
        fn after_call(&self, _call: &CallInvocation, outcome: &Outcome, _elapsed: Duration) {
            self.after_outcomes.lock().unwrap().push(outcome.clone());
        }
    }

    struct SyncOnlyService;
    impl ExternService for SyncOnlyService {
        fn service(&self) -> &str {
            "sync_only"
        }
        fn version(&self) -> u32 {
            1
        }
        fn methods(&self) -> Vec<String> {
            vec!["ping".to_string()]
        }
        fn trace_native_calls(&self) -> bool {
            true
        }
        fn is_async_stream(&self) -> bool {
            false
        }
        fn call(&self, _ctx: CallContext, _m: String, _a: Config) -> BoxFuture<Result<Config>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
    }

    let app = App::new();
    let sink = Arc::new(RecordingSink::default());
    assert!(app.set_trace_sink(sink.clone()));
    let after_outcomes = Arc::new(Mutex::new(Vec::new()));
    app.add_call_interceptor(Arc::new(YieldingAllowInterceptor {
        after_outcomes: Arc::clone(&after_outcomes),
    }));

    app.plugin(
        plugin_fn("sync-only-provider", Inject::default(), |ctx, _| {
            Box::pin(async move {
                let s = Arc::new(SyncOnlyService);
                ctx.provide("sync_only", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    let root_ctx = app.root.clone();
    let mut stream = std::thread::spawn(move || {
        root_ctx
            .call_iface_stream("sync_only", 1, "ping", json!({}))
            .expect("returns stream that fails with LifecycleUnavailable")
    })
    .join()
    .unwrap();
    let err = stream.next().await.unwrap_err();
    let se = err
        .downcast_ref::<cordis_core::StreamError>()
        .expect("StreamError");
    assert_eq!(se.code(), "cordis.stream.lifecycle_unavailable");

    let recs = sink.take();
    assert_eq!(recs.len(), 1);
    assert_eq!(
        recs[0].outcome,
        Outcome::Err("cordis.stream.lifecycle_unavailable".into())
    );
    let recorded = after_outcomes.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![Outcome::Err("cordis.stream.lifecycle_unavailable".into())]
    );
    app.close().await;
}

#[tokio::test]
async fn interceptor_only_without_trace_sink_propagates_span_tree_and_unwinds_entered_only() {
    struct SpanAndOrderRecorder {
        name: &'static str,
        deny_leaf: bool,
        events: Arc<Mutex<Vec<String>>>,
        leaf_spans: Arc<Mutex<Vec<(u64, u64)>>>,
    }

    impl CallInterceptor for SpanAndOrderRecorder {
        fn name(&self) -> &str {
            self.name
        }

        fn before_call(
            &self,
            call: CallInvocation,
            _args: Config,
            _cancel: CancelToken,
        ) -> BoxFuture<std::result::Result<InterceptDecision, ErrorPayload>> {
            self.events.lock().unwrap().push(format!(
                "before:{}:{}.{}",
                self.name, call.service, call.method
            ));
            if call.service.as_ref() == "leaf" {
                self.leaf_spans
                    .lock()
                    .unwrap()
                    .push((call.call_id, call.parent_call_id));
            }
            let deny = self.deny_leaf && call.service.as_ref() == "leaf";
            Box::pin(async move {
                if deny {
                    return Ok(InterceptDecision::Deny(
                        ErrorPayload::new("denied at i2")
                            .with_code("i2.denied")
                            .with_category("business")
                            .with_certainty("not_executed"),
                    ));
                }
                Ok(InterceptDecision::Allow)
            })
        }

        fn after_call(&self, call: &CallInvocation, _outcome: &Outcome, _elapsed: Duration) {
            self.events.lock().unwrap().push(format!(
                "after:{}:{}.{}",
                self.name, call.service, call.method
            ));
        }
    }

    // Part A: Interceptor-only app (no TraceSink) must still propagate call_id -> parent_call_id.
    let app = App::new();
    let events = Arc::new(Mutex::new(Vec::new()));
    let leaf_spans = Arc::new(Mutex::new(Vec::new()));
    app.add_call_interceptor(Arc::new(SpanAndOrderRecorder {
        name: "i1",
        deny_leaf: false,
        events: Arc::clone(&events),
        leaf_spans: Arc::clone(&leaf_spans),
    }));

    let calls = Arc::new(AtomicUsize::new(0));
    let seen_spans = Arc::new(Mutex::new(Vec::new()));
    let c1 = Arc::clone(&calls);
    let sp1 = Arc::clone(&seen_spans);
    app.plugin(
        plugin_fn("leaf", Inject::default(), move |ctx, _| {
            let calls = Arc::clone(&c1);
            let seen_spans = Arc::clone(&sp1);
            Box::pin(async move {
                let s = Arc::new(LeafService {
                    calls,
                    seen_args: Arc::new(Mutex::new(Vec::new())),
                    seen_spans,
                });
                ctx.provide("leaf", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();
    app.plugin(
        plugin_fn("mid", Inject::of(&["leaf"]), |ctx, _| {
            Box::pin(async move {
                let s = Arc::new(MidService { ctx: ctx.clone() });
                ctx.provide("mid", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    let out = app
        .root
        .call_iface("mid", 1, "forward", json!({ "x": 1 }))
        .await
        .unwrap();
    assert_eq!(out["ok"], true);
    let recorded_leaf = leaf_spans.lock().unwrap().clone();
    assert_eq!(recorded_leaf.len(), 1);
    assert_ne!(recorded_leaf[0].0, 0);
    assert_ne!(
        recorded_leaf[0].1, 0,
        "interceptor-only nested call must inherit non-zero parent_call_id"
    );
    app.close().await;

    // Part B: [i1_allow, i2_deny, i3_never_entered] -> i3 must never receive before_call OR after_call.
    let app2 = App::new();
    let events2 = Arc::new(Mutex::new(Vec::new()));
    let spans2 = Arc::new(Mutex::new(Vec::new()));
    app2.add_call_interceptor(Arc::new(SpanAndOrderRecorder {
        name: "i1",
        deny_leaf: false,
        events: Arc::clone(&events2),
        leaf_spans: Arc::clone(&spans2),
    }));
    app2.add_call_interceptor(Arc::new(SpanAndOrderRecorder {
        name: "i2",
        deny_leaf: true,
        events: Arc::clone(&events2),
        leaf_spans: Arc::clone(&spans2),
    }));
    app2.add_call_interceptor(Arc::new(SpanAndOrderRecorder {
        name: "i3",
        deny_leaf: false,
        events: Arc::clone(&events2),
        leaf_spans: Arc::clone(&spans2),
    }));
    let calls2 = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&calls2);
    app2.plugin(
        plugin_fn("leaf", Inject::default(), move |ctx, _| {
            let calls = Arc::clone(&c2);
            Box::pin(async move {
                let s = Arc::new(LeafService {
                    calls,
                    seen_args: Arc::new(Mutex::new(Vec::new())),
                    seen_spans: Arc::new(Mutex::new(Vec::new())),
                });
                ctx.provide("leaf", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    let err = app2
        .root
        .call_iface("leaf", 1, "echo", json!({}))
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<ErrorPayload>().unwrap().code,
        "i2.denied"
    );
    assert_eq!(calls2.load(Ordering::SeqCst), 0);
    let evs = events2.lock().unwrap().clone();
    assert_eq!(
        evs,
        vec![
            "before:i1:leaf.echo",
            "before:i2:leaf.echo",
            "after:i2:leaf.echo",
            "after:i1:leaf.echo",
        ]
    );
    app2.close().await;
}

/// Note: a disposed plugin `Ctx` fails earlier at `resolve` with `Error::Inactive`, so
/// calling from `root_ctx` outside Tokio exercises the non-fiber / `spawn_native_task` fallback path.
#[tokio::test]
async fn no_fiber_async_interceptor_on_non_native_traced_service_records_trace() {
    struct SyncNonNativeService;
    impl ExternService for SyncNonNativeService {
        fn service(&self) -> &str {
            "non_native"
        }
        fn version(&self) -> u32 {
            1
        }
        fn methods(&self) -> Vec<String> {
            vec!["ping".to_string()]
        }
        fn trace_native_calls(&self) -> bool {
            false
        }
        fn is_async_stream(&self) -> bool {
            false
        }
        fn call(&self, _ctx: CallContext, _m: String, _a: Config) -> BoxFuture<Result<Config>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
    }
    struct YieldingAllow;
    impl CallInterceptor for YieldingAllow {
        fn name(&self) -> &str {
            "yielding_allow"
        }
        fn before_call(
            &self,
            _call: CallInvocation,
            _args: Config,
            _cancel: CancelToken,
        ) -> BoxFuture<std::result::Result<InterceptDecision, ErrorPayload>> {
            Box::pin(async {
                tokio::task::yield_now().await;
                Ok(InterceptDecision::Allow)
            })
        }
    }

    let app = App::new();
    let sink = Arc::new(RecordingSink::default());
    assert!(app.set_trace_sink(sink.clone()));
    app.add_call_interceptor(Arc::new(YieldingAllow));
    app.plugin(
        plugin_fn("non-native-provider", Inject::default(), |ctx, _| {
            Box::pin(async move {
                let s = Arc::new(SyncNonNativeService);
                ctx.provide("non_native", Dyn::shared(Arc::clone(&s)).with_adapter(s))?;
                Ok(())
            })
        }),
        Config::Null,
    )
    .await
    .unwrap();

    let root_ctx = app.root.clone();
    let mut stream = std::thread::spawn(move || {
        root_ctx
            .call_iface_stream("non_native", 1, "ping", json!({}))
            .expect("returns stream failing with LifecycleUnavailable")
    })
    .join()
    .unwrap();
    let err = stream.next().await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<cordis_core::StreamError>()
            .unwrap()
            .code(),
        "cordis.stream.lifecycle_unavailable"
    );
    let recs = sink.take();
    assert_eq!(recs.len(), 1);
    assert_eq!(
        recs[0].outcome,
        Outcome::Err("cordis.stream.lifecycle_unavailable".into())
    );
    app.close().await;
}
