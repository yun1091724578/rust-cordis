//! Generic out-of-process T3 worker supervisor (ADR 0003):
//! - Spawns a single multiplexed child worker with cleared environment + allowlist and OS process
//!   tree / resource-limit isolation (`ManagedChild`);
//! - Performs `Hello` protocol negotiation + versioned `Configure` handshake (eliminating
//!   concurrent `reconfigure` TOCTOU races via monotonic `config_gen`);
//! - Enforces rust-cordis ADR 0001 §4 cancellation: enqueues one-way `Cancel` frame (non-blocking)
//!   and settles locally immediately without waiting for worker acknowledgment;
//! - Monitors worker liveness via periodic `Ping`/`Pong` heartbeats, detects crashes/hangs even
//!   when stdin pipe buffers are full (dedicated non-blocking writer thread + kill-before-close),
//!   fails all in-flight calls with `certainty = "unknown"`, and lazily restarts with persistent
//!   exponential backoff + circuit breaker.
//!
//! Intentionally free of any service-specific (`tools@1`) coupling so it can be extracted verbatim
//! into a standalone `rust-cordis-process` crate depending only on `rust-cordis-core`.

use crate::blocking::{run_blocking_io, BlockingError};
use crate::os_job::{
    apply_filtered_env, is_allowed_env_name, strip_windows_verbatim_prefix, JobLimits, ManagedChild,
};
use crate::sandbox::{DefaultProcessLauncher, ProcessLauncher, SandboxCapabilities, SandboxPolicy};
use crate::transport::{
    start_pipe_io, CancelDisposition, FrameWriter, PendingTable, PipeHandles, SendFrameError,
    StderrTail, StreamEvent,
};
use crate::wire::{
    sha256_file_hex, HostToWorker, WireCallerIdentity, WireErrorCodes, WireErrorPayload,
    DEFAULT_MAX_FRAME_BYTES, DEFAULT_WIRE_PROTOCOL_VERSION, MAX_ALLOWED_FRAME_BYTES,
};
use cordis_core::{CancelToken, Ctx, PushOutcome, StreamSink};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

pub const DEFAULT_HANDSHAKE_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_HEARTBEAT_INTERVAL_MS: u64 = 5_000;
pub const DEFAULT_HEARTBEAT_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_SHUTDOWN_GRACE_MS: u64 = 500;
pub const DEFAULT_MAX_RESTARTS_IN_WINDOW: usize = 5;
pub const DEFAULT_RESTART_WINDOW_MS: u64 = 30_000;
pub const DEFAULT_CIRCUIT_COOLDOWN_MS: u64 = 10_000;
pub const DEFAULT_BACKOFF_BASE_MS: u64 = 50;
pub const DEFAULT_BACKOFF_MAX_MS: u64 = 2_000;

/// Generic specification for launching and supervising a T3 worker executable.
#[derive(Debug, Clone)]
pub struct WorkerSpec {
    pub binary_path: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub protocol_version: String,
    pub error_codes: WireErrorCodes,
    pub inherit_all_env: bool,
    pub env_allowlist: Vec<String>,
    pub expected_sha256: Option<String>,
    pub max_frame_bytes: usize,
    pub handshake_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub shutdown_grace: Duration,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    pub max_restarts_in_window: usize,
    pub restart_window: Duration,
    pub circuit_cooldown: Duration,
    pub job_limits: JobLimits,
    pub sandbox: SandboxPolicy,
    pub launcher: Option<Arc<dyn ProcessLauncher>>,
}

impl WorkerSpec {
    pub fn new(binary_path: PathBuf, cwd: PathBuf, env_allowlist: Vec<String>) -> Self {
        Self {
            binary_path,
            args: Vec::new(),
            cwd,
            protocol_version: DEFAULT_WIRE_PROTOCOL_VERSION.to_string(),
            error_codes: WireErrorCodes::default(),
            inherit_all_env: false,
            env_allowlist,
            expected_sha256: None,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            handshake_timeout: Duration::from_millis(DEFAULT_HANDSHAKE_TIMEOUT_MS),
            heartbeat_interval: Duration::from_millis(DEFAULT_HEARTBEAT_INTERVAL_MS),
            heartbeat_timeout: Duration::from_millis(DEFAULT_HEARTBEAT_TIMEOUT_MS),
            shutdown_grace: Duration::from_millis(DEFAULT_SHUTDOWN_GRACE_MS),
            backoff_base: Duration::from_millis(DEFAULT_BACKOFF_BASE_MS),
            backoff_max: Duration::from_millis(DEFAULT_BACKOFF_MAX_MS),
            max_restarts_in_window: DEFAULT_MAX_RESTARTS_IN_WINDOW,
            restart_window: Duration::from_millis(DEFAULT_RESTART_WINDOW_MS),
            circuit_cooldown: Duration::from_millis(DEFAULT_CIRCUIT_COOLDOWN_MS),
            job_limits: JobLimits::default(),
            sandbox: SandboxPolicy::default(),
            launcher: None,
        }
    }

    pub fn with_sandbox(mut self, sandbox: SandboxPolicy) -> Self {
        self.sandbox = sandbox;
        self
    }

    pub fn with_launcher(mut self, launcher: Arc<dyn ProcessLauncher>) -> Self {
        self.launcher = Some(launcher);
        self
    }
}

/// Per-call metadata forwarded over the T3 wire envelope (`Req` / `ReqStream`).
#[derive(Debug, Clone, Default)]
pub struct WorkerCallMeta {
    pub deadline_ms: Option<u64>,
    pub correlation_id: Option<String>,
    pub caller: Option<WireCallerIdentity>,
    pub call_id: Option<u64>,
    pub parent_call_id: Option<u64>,
}

enum InFlightKind {
    Request,
    Stream,
}

/// RAII guard ensuring every dispatched T3 request or stream is removed from `PendingTable` and
/// receives a one-way `Cancel` frame even when the outer caller future is dropped (e.g. `timeout`
/// or `select!` cancellation).
struct InFlightGuard {
    worker: Arc<LiveWorker>,
    id: u64,
    kind: InFlightKind,
    caller_cancel: CancelToken,
    active: bool,
}

impl InFlightGuard {
    fn new(
        worker: Arc<LiveWorker>,
        id: u64,
        kind: InFlightKind,
        caller_cancel: CancelToken,
    ) -> Self {
        Self {
            worker,
            id,
            kind,
            caller_cancel,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }

    fn cancel_now(&mut self, reason: &str) -> CancelDisposition {
        self.active = false;
        match self.kind {
            InFlightKind::Request => self.worker.pending.remove_request(self.id),
            InFlightKind::Stream => self.worker.pending.remove_stream(self.id),
        }
        self.worker
            .writer
            .cancel_request(self.id, reason.to_string())
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.active {
            let reason = if self.caller_cancel.is_cancelled() {
                "host_cancel"
            } else {
                "host_lifecycle"
            };
            let _ = self.cancel_now(reason);
        }
    }
}

/// Live OS child process + OS process-tree guard + NDJSON transport for a single worker generation.
struct LiveWorker {
    pid: u32,
    binary_sha256: Option<Arc<str>>,
    supports_stream: AtomicBool,
    sandbox_capabilities: SandboxCapabilities,
    error_codes: WireErrorCodes,
    writer: Arc<FrameWriter>,
    pending: Arc<PendingTable>,
    proc_handle: Mutex<ManagedChild>,
}

impl Drop for LiveWorker {
    fn drop(&mut self) {
        self.pending.fail_all(WireErrorPayload::disconnected(
            &self.error_codes,
            "worker dropped before completing in-flight requests",
        ));
        self.writer.close_immediate();
    }
}

impl LiveWorker {
    /// Non-blocking emergency kill: settle all waiters, close outbound queue, and terminate the
    /// worker process tree immediately without blocking on `child.wait()`.
    fn kill_fast(&self, err: WireErrorPayload) {
        self.pending.fail_all(err);
        self.writer.close_immediate();
        let mut handle = self.proc_handle.lock().unwrap_or_else(|e| e.into_inner());
        handle.terminate_fast();
    }

    /// Blocking kill + OS reap: MUST only be invoked on a dedicated OS/blocking thread or `Drop`.
    /// Order guarantees process termination happens BEFORE pipe teardown can block anything.
    fn kill_and_reap_blocking(&self, err: WireErrorPayload) {
        self.pending.fail_all(err);
        self.writer.close_immediate();
        let mut handle = self.proc_handle.lock().unwrap_or_else(|e| e.into_inner());
        handle.terminate_and_reap();
    }

    /// Blocking graceful shutdown: send `Shutdown`, close queue, wait up to `grace`, then force
    /// kill and reap the process tree. MUST only be called on a blocking thread.
    fn graceful_shutdown_blocking(&self, grace: Duration) {
        let _ = self.writer.send_frame(&HostToWorker::Shutdown {
            deadline_ms: u64::try_from(grace.as_millis()).unwrap_or(500),
        });
        self.writer.close_after_control();
        self.pending.fail_all(WireErrorPayload::host_lifecycle(
            "unknown",
            "worker shutting down",
        ));

        let deadline = Instant::now()
            .checked_add(grace)
            .unwrap_or_else(Instant::now);
        loop {
            let done = {
                let mut handle = self.proc_handle.lock().unwrap_or_else(|e| e.into_inner());
                handle.is_reaped() || matches!(handle.try_wait(), Ok(Some(_)) | Err(_))
            };
            if done {
                return;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut handle = self.proc_handle.lock().unwrap_or_else(|e| e.into_inner());
        handle.terminate_and_reap();
    }
}

enum SupervisorPhase {
    Idle,
    Ready(Arc<LiveWorker>),
    Backoff { next_attempt_at: Instant },
    Tripped { until: Instant },
    Draining,
}

impl SupervisorPhase {
    fn into_worker(self) -> Option<Arc<LiveWorker>> {
        match self {
            Self::Ready(w) => Some(w),
            _ => None,
        }
    }
}

struct SupervisorState {
    phase: SupervisorPhase,
    latest_config: Value,
    config_gen: u64,
    consecutive_failures: u32,
    recent_failures: VecDeque<Instant>,
}

/// Supervised single-worker T3 RPC client reusable across any Cordis service.
pub struct WorkerSupervisor {
    spec: WorkerSpec,
    state: Mutex<SupervisorState>,
    start_gate: AsyncMutex<()>,
    shutdown_cancel: CancelToken,
}

impl WorkerSupervisor {
    pub fn new(mut spec: WorkerSpec, initial_config: Value) -> Arc<Self> {
        spec.max_frame_bytes = if spec.max_frame_bytes == 0 {
            DEFAULT_MAX_FRAME_BYTES
        } else {
            spec.max_frame_bytes.clamp(1024, MAX_ALLOWED_FRAME_BYTES)
        };
        Arc::new(Self {
            spec,
            state: Mutex::new(SupervisorState {
                phase: SupervisorPhase::Idle,
                latest_config: initial_config,
                config_gen: 1,
                consecutive_failures: 0,
                recent_failures: VecDeque::new(),
            }),
            start_gate: AsyncMutex::new(()),
            shutdown_cancel: CancelToken::new(),
        })
    }

    /// Start the periodic fiber-scoped heartbeat watchdog (uses `Ctx::spawn_scoped`, zero raw
    /// Tokio spawns). When the owning fiber unloads, `scoped_cancel` shuts down the worker cleanly.
    pub fn attach_to_fiber(self: &Arc<Self>, ctx: &Ctx) -> cordis_core::Result<()> {
        let sup = Arc::clone(self);
        let interval = self.spec.heartbeat_interval;
        let timeout = self.spec.heartbeat_timeout;
        let shutdown_cancel = self.shutdown_cancel.clone();

        ctx.spawn_scoped(move |scoped_cancel| {
            let stop = CancelToken::link_all([&scoped_cancel, &shutdown_cancel]);
            async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = stop.cancelled() => {
                            sup.shutdown().await;
                            return;
                        }
                        _ = tokio::time::sleep(interval) => {}
                    }
                    if stop.is_cancelled() {
                        sup.shutdown().await;
                        return;
                    }
                    let maybe_worker = {
                        let guard = sup.state.lock().unwrap_or_else(|e| e.into_inner());
                        match &guard.phase {
                            SupervisorPhase::Ready(w) => Some(Arc::clone(w)),
                            _ => None,
                        }
                    };
                    let Some(worker) = maybe_worker else {
                        continue;
                    };
                    if let Err(err) = sup.ping_worker(&worker, timeout, &stop).await {
                        if !stop.is_cancelled() {
                            sup.handle_worker_failure_async(&worker, err).await;
                        }
                    }
                }
            }
        })
        .map_err(|e| -> cordis_core::Error {
            format!("failed to attach worker heartbeat: {e}").into()
        })?;
        Ok(())
    }

    pub fn current_worker_pid(&self) -> Option<u32> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.phase {
            SupervisorPhase::Ready(w) => Some(w.pid),
            _ => None,
        }
    }

    /// SHA-256 hex digest of the currently published `Ready` worker binary (`None` when idle,
    /// draining, or failed before handshake completion).
    pub fn verified_binary_sha256(&self) -> Option<Arc<str>> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.phase {
            SupervisorPhase::Ready(w) => w.binary_sha256.clone(),
            _ => None,
        }
    }

    pub fn effective_sandbox_capabilities(&self) -> Option<SandboxCapabilities> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.phase {
            SupervisorPhase::Ready(w) => Some(w.sandbox_capabilities),
            _ => None,
        }
    }

    pub fn is_tripped(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        matches!(guard.phase, SupervisorPhase::Tripped { until } if Instant::now() < until)
    }

    /// Ensure the worker is started and configured (eager mount check or lazy recovery).
    pub async fn ensure_ready(
        self: &Arc<Self>,
        cancel: &CancelToken,
    ) -> std::result::Result<(), WireErrorPayload> {
        self.ensure_live(cancel, cancel).await.map(|_| ())
    }

    async fn ensure_live(
        self: &Arc<Self>,
        cancel: &CancelToken,
        caller_cancel: &CancelToken,
    ) -> std::result::Result<Arc<LiveWorker>, WireErrorPayload> {
        // Fast path: already ready and transport open.
        {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let SupervisorPhase::Ready(w) = &guard.phase {
                if !w.pending.is_closed() {
                    return Ok(Arc::clone(w));
                }
            }
        }

        let eff_cancel = CancelToken::link_all([cancel, &self.shutdown_cancel]);

        let _gate = tokio::select! {
            biased;
            _ = eff_cancel.cancelled() => {
                if self.shutdown_cancel.is_cancelled() && !cancel.is_cancelled() {
                    return Err(WireErrorPayload::host_lifecycle(
                        "not_executed",
                        "worker supervisor shut down while waiting for startup",
                    ));
                }
                return Err(WireErrorPayload::host_cancel(
                    "not_executed",
                    "cancelled while waiting for worker startup",
                ));
            }
            g = self.start_gate.lock() => g,
        };

        enum StartPlan {
            AlreadyReady(Arc<LiveWorker>),
            Proceed {
                backoff_wait: Option<Duration>,
                applied_gen: u64,
                config_snapshot: Value,
                stale_worker: Option<Arc<LiveWorker>>,
            },
            Fail {
                err: WireErrorPayload,
                stale_worker: Option<Arc<LiveWorker>>,
            },
        }

        let plan = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &guard.phase {
                SupervisorPhase::Ready(w) if !w.pending.is_closed() => {
                    StartPlan::AlreadyReady(Arc::clone(w))
                }
                SupervisorPhase::Ready(_) => {
                    // Transport already closed; extract dead worker out of the lock before reaping.
                    let prev = std::mem::replace(&mut guard.phase, SupervisorPhase::Idle);
                    self.transition_to_failure_state(&mut guard);
                    match guard.phase {
                        SupervisorPhase::Tripped { until } if Instant::now() < until => {
                            StartPlan::Fail {
                                err: WireErrorPayload::unavailable(
                                    &self.spec.error_codes,
                                    "worker circuit breaker is open after repeated crashes",
                                ),
                                stale_worker: prev.into_worker(),
                            }
                        }
                        SupervisorPhase::Backoff { next_attempt_at } => {
                            let d = next_attempt_at.saturating_duration_since(Instant::now());
                            StartPlan::Proceed {
                                backoff_wait: (!d.is_zero()).then_some(d),
                                applied_gen: guard.config_gen,
                                config_snapshot: guard.latest_config.clone(),
                                stale_worker: prev.into_worker(),
                            }
                        }
                        _ => StartPlan::Proceed {
                            backoff_wait: None,
                            applied_gen: guard.config_gen,
                            config_snapshot: guard.latest_config.clone(),
                            stale_worker: prev.into_worker(),
                        },
                    }
                }
                SupervisorPhase::Draining => StartPlan::Fail {
                    err: WireErrorPayload::host_lifecycle(
                        "not_executed",
                        "worker supervisor is shutting down",
                    ),
                    stale_worker: None,
                },
                SupervisorPhase::Tripped { until } => {
                    let now = Instant::now();
                    if now < *until {
                        StartPlan::Fail {
                            err: WireErrorPayload::unavailable(
                                &self.spec.error_codes,
                                "worker circuit breaker is open after repeated crashes",
                            ),
                            stale_worker: None,
                        }
                    } else {
                        // Cooldown elapsed: reset failure window cleanly so post-recovery traffic
                        // is not immediately re-tripped by pre-cooldown timestamps.
                        guard.recent_failures.clear();
                        guard.consecutive_failures = 0;
                        guard.phase = SupervisorPhase::Idle;
                        StartPlan::Proceed {
                            backoff_wait: None,
                            applied_gen: guard.config_gen,
                            config_snapshot: guard.latest_config.clone(),
                            stale_worker: None,
                        }
                    }
                }
                SupervisorPhase::Backoff { next_attempt_at } => {
                    let wait = next_attempt_at.saturating_duration_since(Instant::now());
                    StartPlan::Proceed {
                        backoff_wait: (!wait.is_zero()).then_some(wait),
                        applied_gen: guard.config_gen,
                        config_snapshot: guard.latest_config.clone(),
                        stale_worker: None,
                    }
                }
                SupervisorPhase::Idle => StartPlan::Proceed {
                    backoff_wait: None,
                    applied_gen: guard.config_gen,
                    config_snapshot: guard.latest_config.clone(),
                    stale_worker: None,
                },
            }
        };

        let (backoff_wait, mut applied_gen, config_snapshot, stale_worker) = match plan {
            StartPlan::AlreadyReady(w) => return Ok(w),
            StartPlan::Fail { err, stale_worker } => {
                if let Some(dead) = stale_worker {
                    self.reap_worker_async(dead, err.clone()).await;
                }
                return Err(err);
            }
            StartPlan::Proceed {
                backoff_wait,
                applied_gen,
                config_snapshot,
                stale_worker,
            } => (backoff_wait, applied_gen, config_snapshot, stale_worker),
        };

        if let Some(dead) = stale_worker {
            self.reap_worker_async(
                dead,
                WireErrorPayload::disconnected(&self.spec.error_codes, "replacing dead worker"),
            )
            .await;
        }

        if let Some(wait) = backoff_wait {
            tokio::select! {
                biased;
                _ = eff_cancel.cancelled() => {
                    if self.shutdown_cancel.is_cancelled() && !cancel.is_cancelled() {
                        return Err(WireErrorPayload::host_lifecycle(
                            "not_executed",
                            "worker supervisor shut down during restart backoff",
                        ));
                    }
                    return Err(WireErrorPayload::host_cancel(
                        "not_executed",
                        "cancelled during worker restart backoff",
                    ));
                }
                _ = tokio::time::sleep(wait) => {}
            }
            if matches!(
                self.state.lock().unwrap_or_else(|e| e.into_inner()).phase,
                SupervisorPhase::Draining
            ) {
                return Err(WireErrorPayload::host_lifecycle(
                    "not_executed",
                    "worker supervisor is shutting down",
                ));
            }
        }

        let worker = match self
            .launch_and_handshake(config_snapshot, &eff_cancel, caller_cancel)
            .await
        {
            Ok(w) => w,
            Err(err) => {
                // Do not penalize circuit breaker on caller-initiated cancellation or policy rejections.
                if err.category != "cancel" && err.category != "policy" {
                    self.record_failure_locked();
                }
                return Err(err);
            }
        };

        enum PublishStep {
            Draining,
            NeedsConfigure(u64, Value),
            Published(Option<Arc<LiveWorker>>),
        }

        // Reconcile any `reconfigure()` calls that raced with `launch_and_handshake` before
        // publishing `SupervisorPhase::Ready(worker)` so hot updates can never be silently lost.
        loop {
            let step = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(guard.phase, SupervisorPhase::Draining) {
                    PublishStep::Draining
                } else if guard.config_gen != applied_gen {
                    PublishStep::NeedsConfigure(guard.config_gen, guard.latest_config.clone())
                } else {
                    let prev = std::mem::replace(
                        &mut guard.phase,
                        SupervisorPhase::Ready(Arc::clone(&worker)),
                    );
                    PublishStep::Published(prev.into_worker())
                }
            };

            match step {
                PublishStep::Draining => {
                    self.shutdown_worker_async(worker).await;
                    return Err(WireErrorPayload::host_lifecycle(
                        "not_executed",
                        "worker supervisor shut down during startup",
                    ));
                }
                PublishStep::Published(old) => {
                    if let Some(old_worker) = old {
                        self.reap_worker_async(
                            old_worker,
                            WireErrorPayload::host_lifecycle(
                                "unknown",
                                "superseded by newer worker generation",
                            ),
                        )
                        .await;
                    }
                    return Ok(worker);
                }
                PublishStep::NeedsConfigure(next_gen, next_cfg) => {
                    if let Err(err) = self
                        .send_configure_and_await(&worker, next_cfg, &eff_cancel, caller_cancel)
                        .await
                    {
                        self.reap_worker_async(worker, err.clone()).await;
                        if err.category != "cancel" {
                            self.record_failure_locked();
                        }
                        return Err(err);
                    }
                    applied_gen = next_gen;
                }
            }
        }
    }

    /// Forward an RPC request to the worker with immediate local cancellation settlement
    /// (rust-cordis ADR 0001 §4).
    #[allow(clippy::too_many_arguments)]
    pub async fn call(
        self: &Arc<Self>,
        method: &str,
        args: Value,
        deadline_ms: Option<u64>,
        correlation_id: Option<String>,
        caller: Option<WireCallerIdentity>,
        cancel: &CancelToken,
        caller_cancel: &CancelToken,
    ) -> std::result::Result<Value, WireErrorPayload> {
        self.call_with_attribution(
            method,
            args,
            deadline_ms,
            correlation_id,
            caller,
            cancel,
            caller_cancel,
        )
        .await
        .0
    }

    /// Forward an RPC request to the worker and return both the outcome and the immutable
    /// `binary_sha256` of the exact [`LiveWorker`] generation that received the call (`None` if
    /// rejected before dispatch or excised before hitting the pipe).
    #[allow(clippy::too_many_arguments)]
    pub async fn call_with_attribution(
        self: &Arc<Self>,
        method: &str,
        args: Value,
        deadline_ms: Option<u64>,
        correlation_id: Option<String>,
        caller: Option<WireCallerIdentity>,
        cancel: &CancelToken,
        caller_cancel: &CancelToken,
    ) -> (
        std::result::Result<Value, WireErrorPayload>,
        Option<Arc<str>>,
    ) {
        self.call_with_meta(
            method,
            args,
            WorkerCallMeta {
                deadline_ms,
                correlation_id,
                caller,
                call_id: None,
                parent_call_id: None,
            },
            cancel,
            caller_cancel,
        )
        .await
    }

    /// Forward an RPC request with full [`WorkerCallMeta`] (including `call_id` / `parent_call_id`).
    pub async fn call_with_meta(
        self: &Arc<Self>,
        method: &str,
        args: Value,
        meta: WorkerCallMeta,
        cancel: &CancelToken,
        caller_cancel: &CancelToken,
    ) -> (
        std::result::Result<Value, WireErrorPayload>,
        Option<Arc<str>>,
    ) {
        if cancel.is_cancelled() {
            return (Err(cancel_payload(caller_cancel, "not_executed")), None);
        }
        let worker = match self.ensure_live(cancel, caller_cancel).await {
            Ok(w) => w,
            Err(err) => return (Err(err), None),
        };
        self.call_with_meta_on_worker(&worker, method, args, meta, cancel, caller_cancel)
            .await
    }

    async fn call_with_meta_on_worker(
        self: &Arc<Self>,
        worker: &Arc<LiveWorker>,
        method: &str,
        args: Value,
        meta: WorkerCallMeta,
        cancel: &CancelToken,
        caller_cancel: &CancelToken,
    ) -> (
        std::result::Result<Value, WireErrorPayload>,
        Option<Arc<str>>,
    ) {
        let worker_sha = worker.binary_sha256.clone();
        let id = worker.pending.alloc_req_id();
        let rx = match worker.pending.register_request(id) {
            Ok(rx) => rx,
            Err(_) => {
                return (
                    Err(WireErrorPayload::unavailable(
                        &self.spec.error_codes,
                        "worker transport closed before request dispatch",
                    )),
                    None,
                );
            }
        };

        let req_frame = HostToWorker::Req {
            id,
            method: method.to_string(),
            args,
            deadline_ms: meta.deadline_ms,
            correlation_id: meta.correlation_id,
            caller: meta.caller,
            call_id: meta.call_id,
            parent_call_id: meta.parent_call_id,
        };
        if let Err(send_err) = worker.writer.send_frame(&req_frame) {
            worker.pending.remove_request(id);
            return match send_err {
                SendFrameError::Overloaded(err) => (Err(err), None),
                SendFrameError::Broken(err) => {
                    self.handle_worker_failure_async(worker, err.clone()).await;
                    (Err(err), worker_sha)
                }
            };
        }
        let mut guard = InFlightGuard::new(
            Arc::clone(worker),
            id,
            InFlightKind::Request,
            caller_cancel.clone(),
        );

        tokio::select! {
            biased;
            reply = rx => {
                guard.disarm();
                match reply {
                    Ok(Ok(val)) => {
                        self.record_success();
                        (Ok(val), worker_sha)
                    }
                    Ok(Err(err)) => {
                        if err.category == "business" {
                            self.record_success();
                        }
                        (Err(err), worker_sha)
                    }
                    Err(_) => (
                        Err(WireErrorPayload::disconnected(
                            &self.spec.error_codes,
                            "worker disconnected before completing request",
                        )),
                        worker_sha,
                    ),
                }
            }
            _ = cancel.cancelled() => {
                // ADR 0001 §4: excise from memory queue if unsent (`not_executed`), otherwise
                // enqueue one-way cancel frame and settle immediately (`unknown`).
                let reason = if caller_cancel.is_cancelled() {
                    "host_cancel"
                } else {
                    "host_lifecycle"
                };
                match guard.cancel_now(reason) {
                    CancelDisposition::ExcisedBeforeSend => {
                        (Err(cancel_payload(caller_cancel, "not_executed")), None)
                    }
                    CancelDisposition::DispatchedToWorker => {
                        (Err(cancel_payload(caller_cancel, "unknown")), worker_sha)
                    }
                }
            }
        }
    }

    /// Forward a credit-backpressured streaming RPC request (`ReqStream` / `StreamCredit` /
    /// `StreamChunk` / `StreamEnd`) to the worker, transparently falling back to a single-value
    /// `Req` when the worker did not advertise `"stream"` capability in `WorkerHello`.
    #[allow(clippy::too_many_arguments)]
    pub async fn call_stream(
        self: &Arc<Self>,
        method: &str,
        args: Value,
        meta: WorkerCallMeta,
        sink: StreamSink,
        output_schema: Option<&Value>,
        window: usize,
        cancel: &CancelToken,
        caller_cancel: &CancelToken,
    ) -> (std::result::Result<(), WireErrorPayload>, Option<Arc<str>>) {
        if cancel.is_cancelled() {
            return (Err(cancel_payload(caller_cancel, "not_executed")), None);
        }
        let worker = match self.ensure_live(cancel, caller_cancel).await {
            Ok(w) => w,
            Err(err) => return (Err(err), None),
        };
        let worker_sha = worker.binary_sha256.clone();

        if !worker.supports_stream.load(Ordering::Acquire) {
            let (res, sha) = self
                .call_with_meta_on_worker(&worker, method, args, meta, cancel, caller_cancel)
                .await;
            let val = match res {
                Ok(v) => v,
                Err(e) => return (Err(e), sha),
            };
            if let Some(schema) = output_schema {
                if let Err(detail) = crate::schema::validate_json_schema(schema, &val) {
                    return (
                        Err(WireErrorPayload::new(
                            "process.schema_violation",
                            "protocol",
                            "reported",
                            "never",
                            format!("output schema validation failed for `{method}`: {detail}"),
                        )),
                        sha,
                    );
                }
            }
            match sink.send(val).await {
                PushOutcome::Sent | PushOutcome::Pending => {
                    sink.close();
                    return (Ok(()), sha);
                }
                PushOutcome::Gone => {
                    return (
                        Err(WireErrorPayload::host_cancel(
                            "unknown",
                            "stream consumer dropped",
                        )),
                        sha,
                    );
                }
            }
        }

        let initial_credits = u32::try_from(window.max(1)).unwrap_or(u32::MAX);
        let id = worker.pending.alloc_req_id();
        let mut rx = match worker.pending.register_stream(id, initial_credits) {
            Ok(rx) => rx,
            Err(_) => {
                return (
                    Err(WireErrorPayload::unavailable(
                        &self.spec.error_codes,
                        "worker transport closed before stream dispatch",
                    )),
                    None,
                );
            }
        };

        let req_frame = HostToWorker::ReqStream {
            id,
            method: method.to_string(),
            args,
            initial_credits,
            deadline_ms: meta.deadline_ms,
            correlation_id: meta.correlation_id,
            caller: meta.caller,
            call_id: meta.call_id,
            parent_call_id: meta.parent_call_id,
        };
        if let Err(send_err) = worker.writer.send_frame(&req_frame) {
            worker.pending.remove_stream(id);
            return match send_err {
                SendFrameError::Overloaded(err) => (Err(err), None),
                SendFrameError::Broken(err) => {
                    self.handle_worker_failure_async(&worker, err.clone()).await;
                    (Err(err), worker_sha)
                }
            };
        }
        let mut guard = InFlightGuard::new(
            Arc::clone(&worker),
            id,
            InFlightKind::Stream,
            caller_cancel.clone(),
        );
        let mut credit_send_err: Option<SendFrameError> = None;

        loop {
            let evt = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let reason = if caller_cancel.is_cancelled() {
                        "host_cancel"
                    } else {
                        "host_lifecycle"
                    };
                    return match guard.cancel_now(reason) {
                        CancelDisposition::ExcisedBeforeSend => {
                            (Err(cancel_payload(caller_cancel, "not_executed")), None)
                        }
                        CancelDisposition::DispatchedToWorker => {
                            (Err(cancel_payload(caller_cancel, "unknown")), worker_sha)
                        }
                    };
                }
                ev = rx.recv() => ev,
            };

            match evt {
                Some(StreamEvent::Chunk(val)) => {
                    if let Some(schema) = output_schema {
                        if let Err(detail) = crate::schema::validate_json_schema(schema, &val) {
                            let _ = guard.cancel_now("schema_violation");
                            return (
                                Err(WireErrorPayload::new(
                                    "process.schema_violation",
                                    "protocol",
                                    "reported",
                                    "never",
                                    format!(
                                        "output schema validation failed for `{method}`: {detail}"
                                    ),
                                )),
                                worker_sha,
                            );
                        }
                    }
                    let outcome = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let reason = if caller_cancel.is_cancelled() {
                                "host_cancel"
                            } else {
                                "host_lifecycle"
                            };
                            let _ = guard.cancel_now(reason);
                            return (Err(cancel_payload(caller_cancel, "unknown")), worker_sha);
                        }
                        out = sink.send(val) => out,
                    };
                    match outcome {
                        PushOutcome::Sent | PushOutcome::Pending => {
                            if credit_send_err.is_none() {
                                // Grant local credit BEFORE sending StreamCredit so a fast worker
                                // chunk can never race ahead of remaining_credits.
                                worker.pending.grant_stream_credit(id, 1);
                                if let Err(send_err) = worker.writer.send_stream_credit(id, 1) {
                                    // Preserve lossless draining of already-buffered chunks and
                                    // `StreamEnd(None)` / `StreamEnd(Some(_))` from `rx`.
                                    credit_send_err = Some(send_err);
                                }
                            }
                        }
                        PushOutcome::Gone => {
                            let _ = guard.cancel_now("host_cancel");
                            return (
                                Err(WireErrorPayload::host_cancel(
                                    "unknown",
                                    "stream consumer dropped",
                                )),
                                worker_sha,
                            );
                        }
                    }
                }
                Some(StreamEvent::End(None)) => {
                    guard.disarm();
                    self.record_success();
                    sink.close();
                    return (Ok(()), worker_sha);
                }
                Some(StreamEvent::End(Some(err))) => {
                    guard.disarm();
                    if err.category == "business" {
                        self.record_success();
                    }
                    return (Err(err), worker_sha);
                }
                None => {
                    guard.disarm();
                    if let Some(send_err) = credit_send_err.take() {
                        match send_err {
                            SendFrameError::Broken(err) => {
                                self.handle_worker_failure_async(&worker, err.clone()).await;
                                return (Err(err), worker_sha);
                            }
                            SendFrameError::Overloaded(err) => {
                                return (Err(err), worker_sha);
                            }
                        }
                    }
                    return (
                        Err(WireErrorPayload::disconnected(
                            &self.spec.error_codes,
                            "worker disconnected before completing stream",
                        )),
                        worker_sha,
                    );
                }
            }
        }
    }

    /// Update stored configuration (`config_gen += 1`) and enqueue a live `Configure` frame if a
    /// worker is currently ready, all under `self.state` so concurrent `reconfigure` calls can
    /// never reorder on the pipe.
    pub fn reconfigure(&self, new_config: Value) -> std::result::Result<(), WireErrorPayload> {
        self.apply_config_update_locked(|_| new_config)
    }

    /// Atomically apply `(path, value)` updates against `SupervisorState::latest_config` using
    /// Cordis dot-path semantics (`split_path`) and push the resulting `Configure` frame if a
    /// worker is currently ready.
    pub fn update_config_paths(
        &self,
        values: &[(String, Value)],
    ) -> std::result::Result<(), WireErrorPayload> {
        let raw_paths: Vec<String> = values.iter().map(|(p, _)| p.clone()).collect();
        if let Err(msg) = cordis_core::validate_volatile_paths(&raw_paths) {
            return Err(WireErrorPayload::new(
                "process.invalid_config_path",
                "protocol",
                "not_executed",
                "never",
                msg,
            ));
        }
        let parsed: Vec<(Vec<String>, &Value)> = values
            .iter()
            .map(|(path, val)| (cordis_core::split_path(path), val))
            .collect();
        self.apply_config_update_locked(|current| {
            let mut next = if current.is_object() {
                current.clone()
            } else {
                Value::Object(serde_json::Map::new())
            };
            for (segments, val) in &parsed {
                let mut cursor = &mut next;
                for seg in &segments[..segments.len() - 1] {
                    if !cursor.is_object() {
                        *cursor = Value::Object(serde_json::Map::new());
                    }
                    let obj = cursor.as_object_mut().expect("object ensured");
                    cursor = obj
                        .entry((*seg).to_string())
                        .or_insert_with(|| Value::Object(serde_json::Map::new()));
                }
                if !cursor.is_object() {
                    *cursor = Value::Object(serde_json::Map::new());
                }
                if let Some(obj) = cursor.as_object_mut() {
                    obj.insert(
                        (*segments.last().expect("non-empty")).to_string(),
                        (*val).clone(),
                    );
                }
            }
            next
        })
    }

    fn apply_config_update_locked<F>(
        &self,
        build_next: F,
    ) -> std::result::Result<(), WireErrorPayload>
    where
        F: FnOnce(&Value) -> Value,
    {
        let mut dead_worker: Option<(Arc<LiveWorker>, WireErrorPayload)> = None;
        let result = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let next_config = build_next(&guard.latest_config);
            if let SupervisorPhase::Ready(w) = &guard.phase {
                if !w.pending.is_closed() {
                    let id = w.pending.alloc_req_id();
                    match w.writer.send_frame(&HostToWorker::Configure {
                        id,
                        config: next_config.clone(),
                    }) {
                        Ok(()) => {
                            guard.latest_config = next_config;
                            guard.config_gen = guard.config_gen.saturating_add(1);
                            Ok(())
                        }
                        Err(SendFrameError::Overloaded(err)) => Err(err),
                        Err(SendFrameError::Broken(err)) => {
                            let prev = std::mem::replace(&mut guard.phase, SupervisorPhase::Idle);
                            self.transition_to_failure_state(&mut guard);
                            if let Some(worker) = prev.into_worker() {
                                dead_worker = Some((worker, err.clone()));
                            }
                            Err(err)
                        }
                    }
                } else {
                    guard.latest_config = next_config;
                    guard.config_gen = guard.config_gen.saturating_add(1);
                    Ok(())
                }
            } else {
                guard.latest_config = next_config;
                guard.config_gen = guard.config_gen.saturating_add(1);
                Ok(())
            }
        };
        if let Some((worker, err)) = dead_worker {
            worker.kill_fast(err);
        }
        result
    }

    /// Gracefully shut down the active worker (or kill its OS process tree after `shutdown_grace`).
    /// Also waits for any in-flight `ensure_live()` startup attempt holding `start_gate` to abort
    /// and clean up before returning.
    pub async fn shutdown(&self) {
        self.shutdown_cancel.cancel();
        let active = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut guard.phase, SupervisorPhase::Draining).into_worker()
        };
        if let Some(worker) = active {
            self.shutdown_worker_async(worker).await;
        }
        let _gate = self.start_gate.lock().await;
        let leftover = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut guard.phase, SupervisorPhase::Draining).into_worker()
        };
        if let Some(worker) = leftover {
            self.shutdown_worker_async(worker).await;
        }
    }

    async fn shutdown_worker_async(&self, worker: Arc<LiveWorker>) {
        let grace = self.spec.shutdown_grace;
        let _ = run_blocking_io(CancelToken::new(), move |_| {
            worker.graceful_shutdown_blocking(grace);
        })
        .await;
    }

    async fn reap_worker_async(&self, worker: Arc<LiveWorker>, err: WireErrorPayload) {
        worker.kill_fast(err.clone());
        let _ = run_blocking_io(CancelToken::new(), move |_| {
            worker.kill_and_reap_blocking(err);
        })
        .await;
    }

    async fn ping_worker(
        &self,
        worker: &Arc<LiveWorker>,
        timeout: Duration,
        stop: &CancelToken,
    ) -> std::result::Result<(), WireErrorPayload> {
        let seq = worker.pending.alloc_ping_seq();
        let rx = worker.pending.register_ping(seq)?;
        worker
            .writer
            .send_frame(&HostToWorker::Ping { seq })
            .map_err(SendFrameError::into_payload)?;
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                worker.pending.remove_ping(seq);
                Ok(())
            }
            res = tokio::time::timeout(timeout, rx) => match res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) => Err(WireErrorPayload::disconnected(
                    &self.spec.error_codes,
                    "worker closed during heartbeat",
                )),
                Err(_) => {
                    worker.pending.remove_ping(seq);
                    Err(WireErrorPayload::disconnected(
                        &self.spec.error_codes,
                        format!(
                            "worker heartbeat ping seq={seq} timed out after {}ms",
                            timeout.as_millis()
                        ),
                    ))
                }
            }
        }
    }

    async fn send_configure_and_await(
        &self,
        worker: &Arc<LiveWorker>,
        config: Value,
        cancel: &CancelToken,
        caller_cancel: &CancelToken,
    ) -> std::result::Result<(), WireErrorPayload> {
        let cfg_id = worker.pending.alloc_req_id();
        let cfg_rx = worker.pending.register_request(cfg_id)?;
        worker
            .writer
            .send_frame(&HostToWorker::Configure { id: cfg_id, config })
            .map_err(SendFrameError::into_payload)?;

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                worker.pending.remove_request(cfg_id);
                Err(cancel_payload(caller_cancel, "not_executed"))
            }
            res = tokio::time::timeout(self.spec.handshake_timeout, cfg_rx) => match res {
                Ok(Ok(Ok(_))) => Ok(()),
                Ok(Ok(Err(err))) => Err(err),
                Ok(Err(_)) => Err(WireErrorPayload::disconnected(
                    &self.spec.error_codes,
                    "worker disconnected during configure handshake",
                )),
                Err(_) => {
                    worker.pending.remove_request(cfg_id);
                    Err(WireErrorPayload::protocol_not_executed(
                        &self.spec.error_codes,
                        format!(
                            "worker configure timed out after {}ms",
                            self.spec.handshake_timeout.as_millis()
                        ),
                    ))
                }
            }
        }
    }

    async fn launch_and_handshake(
        self: &Arc<Self>,
        config: Value,
        cancel: &CancelToken,
        caller_cancel: &CancelToken,
    ) -> std::result::Result<Arc<LiveWorker>, WireErrorPayload> {
        let spec = self.spec.clone();
        let (hello_tx, hello_rx) = oneshot::channel();
        let pending = Arc::new(PendingTable::new(hello_tx));
        let stderr_tail = Arc::new(StderrTail::default());

        let sup_weak = Arc::downgrade(self);
        let spawn_pending = Arc::clone(&pending);
        let spawn_tail = Arc::clone(&stderr_tail);
        let caller_cancelled_flag = caller_cancel.clone();

        let spawned = run_blocking_io(cancel.clone(), move |task_cancel| {
            if task_cancel.is_cancelled() {
                return Err(cancel_payload(
                    &caller_cancelled_flag,
                    "not_executed",
                ));
            }
            let resolved_bin = resolve_worker_binary_path(
                &spec.binary_path,
                &spec.cwd,
                spec.inherit_all_env,
                &spec.env_allowlist,
            );
            let (spawn_target, actual_sha256) = if let Some(expected_hex) = spec.expected_sha256.as_deref() {
                let Some(resolved) = resolved_bin else {
                    return Err(WireErrorPayload::unavailable(
                        &spec.error_codes,
                        format!(
                            "failed resolving worker binary `{}` for SHA-256 verification",
                            spec.binary_path.display()
                        ),
                    ));
                };
                let actual = sha256_file_hex(&resolved).map_err(|e| {
                    WireErrorPayload::unavailable(
                        &spec.error_codes,
                        format!(
                            "failed reading worker binary `{}` for SHA-256 check: {e}",
                            resolved.display()
                        ),
                    )
                })?;
                if !actual.eq_ignore_ascii_case(expected_hex.trim()) {
                    return Err(WireErrorPayload::unavailable(
                        &spec.error_codes,
                        format!(
                            "worker binary SHA-256 mismatch: expected `{expected_hex}`, actual `{actual}`"
                        ),
                    ));
                }
                (resolved, Some(Arc::<str>::from(actual)))
            } else if let Some(resolved) = resolved_bin {
                let sha = sha256_file_hex(&resolved).ok().map(Arc::<str>::from);
                (resolved, sha)
            } else {
                (spec.binary_path.clone(), None)
            };
            if task_cancel.is_cancelled() {
                return Err(cancel_payload(
                    &caller_cancelled_flag,
                    "not_executed",
                ));
            }

            let default_launcher = DefaultProcessLauncher;
            let launcher: &dyn ProcessLauncher = spec
                .launcher
                .as_deref()
                .unwrap_or(&default_launcher);
            let pre_caps = merge_host_sandbox_capabilities(
                launcher.supported_capabilities(&spec.sandbox),
                &spec,
                None,
            );
            if let Err(msg) = spec.sandbox.validate_against(pre_caps) {
                return Err(WireErrorPayload::new(
                    "process.sandbox_unsupported",
                    "policy",
                    "not_executed",
                    "never",
                    msg,
                ));
            }

            let mut cmd = build_worker_command(&spec, &spawn_target);
            let launched = launcher.spawn(&mut cmd, &spec.sandbox).map_err(|e| {
                WireErrorPayload::unavailable(
                    &spec.error_codes,
                    format!("failed to spawn worker `{}`: {e}", spec.binary_path.display()),
                )
            })?;
            let pid = launched.child.id();

            let (mut managed, ui_applied) = ManagedChild::attach_with_ui_restrictions(
                launched.child,
                spec.job_limits,
                spec.sandbox.deny_ui_access,
            )
            .map_err(|e| {
                WireErrorPayload::unavailable(
                    &spec.error_codes,
                    format!("failed applying OS resource limits to worker: {e}"),
                )
            })?;

            let final_caps = merge_host_sandbox_capabilities(
                launched.capabilities,
                &spec,
                Some((&managed, ui_applied)),
            );
            if let Err(msg) = spec.sandbox.validate_against(final_caps) {
                managed.terminate_and_reap();
                return Err(WireErrorPayload::new(
                    "process.sandbox_unsupported",
                    "policy",
                    "not_executed",
                    "never",
                    msg,
                ));
            }

            let (stdin, stdout, stderr) = {
                let Some(child_ref) = managed.child_mut() else {
                    return Err(WireErrorPayload::unavailable(
                        &spec.error_codes,
                        "worker child handle missing after spawn",
                    ));
                };
                let Some(stdin) = child_ref.stdin.take() else {
                    return Err(WireErrorPayload::unavailable(
                        &spec.error_codes,
                        "worker stdin pipe missing",
                    ));
                };
                let Some(stdout) = child_ref.stdout.take() else {
                    return Err(WireErrorPayload::unavailable(
                        &spec.error_codes,
                        "worker stdout pipe missing",
                    ));
                };
                let Some(stderr) = child_ref.stderr.take() else {
                    return Err(WireErrorPayload::unavailable(
                        &spec.error_codes,
                        "worker stderr pipe missing",
                    ));
                };
                (stdin, stdout, stderr)
            };

            // Deferred callback slot populated once `live` Arc is constructed.
            let live_slot: Arc<Mutex<Option<std::sync::Weak<LiveWorker>>>> =
                Arc::new(Mutex::new(None));
            let slot_for_cb = Arc::clone(&live_slot);
            let on_disconnect: Arc<dyn Fn(WireErrorPayload) + Send + Sync> =
                Arc::new(move |err| {
                    let weak_w = slot_for_cb
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let (Some(sup), Some(w)) =
                        (sup_weak.upgrade(), weak_w.and_then(|w| w.upgrade()))
                    {
                        sup.handle_worker_failure_sync(&w, err);
                    }
                });

            let writer = start_pipe_io(
                PipeHandles {
                    stdin,
                    stdout,
                    stderr,
                },
                spec.max_frame_bytes,
                spec.error_codes.clone(),
                spawn_pending,
                spawn_tail,
                on_disconnect,
            )
            .map_err(|e| {
                managed.terminate_and_reap();
                WireErrorPayload::unavailable(
                    &spec.error_codes,
                    format!("failed starting worker pipe I/O threads: {e}"),
                )
            })?;

            let live = Arc::new(LiveWorker {
                pid,
                binary_sha256: actual_sha256,
                supports_stream: AtomicBool::new(false),
                sandbox_capabilities: final_caps,
                error_codes: spec.error_codes.clone(),
                writer,
                pending,
                proc_handle: Mutex::new(managed),
            });
            *live_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&live));

            // If cancelled right as threads came up, tear down immediately on this blocking thread.
            if task_cancel.is_cancelled() {
                let cancel_err = cancel_payload(&caller_cancelled_flag, "not_executed");
                live.kill_and_reap_blocking(cancel_err.clone());
                return Err(cancel_err);
            }
            Ok(live)
        })
        .await;

        let worker = match spawned {
            Ok(Ok(w)) => w,
            Ok(Err(err)) => return Err(err),
            Err(BlockingError::CancelledBeforeStart(_) | BlockingError::CancelledInFlight(_)) => {
                return Err(cancel_payload(caller_cancel, "not_executed"));
            }
            Err(BlockingError::Failed(msg)) => {
                return Err(WireErrorPayload::unavailable(&self.spec.error_codes, msg));
            }
        };

        // Step 1: await `Hello` and negotiate protocol version.
        let hello = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let err = cancel_payload(caller_cancel, "not_executed");
                self.reap_worker_async(worker, err.clone()).await;
                return Err(err);
            }
            res = tokio::time::timeout(self.spec.handshake_timeout, hello_rx) => match res {
                Ok(Ok(Ok(h))) => h,
                Ok(Ok(Err(err))) => {
                    self.reap_worker_async(worker, err.clone()).await;
                    return Err(err);
                }
                Ok(Err(_)) => {
                    let err = WireErrorPayload::unavailable(
                        &self.spec.error_codes,
                        "worker closed before hello handshake",
                    );
                    self.reap_worker_async(worker, err.clone()).await;
                    return Err(err);
                }
                Err(_) => {
                    let err = WireErrorPayload::protocol_not_executed(
                        &self.spec.error_codes,
                        format!(
                            "worker hello handshake timed out after {}ms",
                            self.spec.handshake_timeout.as_millis()
                        ),
                    );
                    self.reap_worker_async(worker, err.clone()).await;
                    return Err(err);
                }
            }
        };

        if hello.proto != self.spec.protocol_version {
            let err = WireErrorPayload::protocol_not_executed(
                &self.spec.error_codes,
                format!(
                    "worker protocol mismatch: expected `{}`, got `{}`",
                    self.spec.protocol_version, hello.proto
                ),
            );
            self.reap_worker_async(worker, err.clone()).await;
            return Err(err);
        }
        worker
            .supports_stream
            .store(hello.supports_stream(), Ordering::Release);

        // Step 2: send initial `Configure` frame and await confirmation.
        if let Err(err) = self
            .send_configure_and_await(&worker, config, cancel, caller_cancel)
            .await
        {
            self.reap_worker_async(worker, err.clone()).await;
            return Err(err);
        }
        Ok(worker)
    }

    /// Invoked from dedicated OS transport I/O threads on pipe EOF/error.
    fn handle_worker_failure_sync(&self, failed: &Arc<LiveWorker>, err: WireErrorPayload) {
        let (prev, should_reap) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let is_current = matches!(
                &guard.phase,
                SupervisorPhase::Ready(cur) if Arc::ptr_eq(cur, failed)
            );
            if is_current {
                let p = std::mem::replace(&mut guard.phase, SupervisorPhase::Idle);
                self.transition_to_failure_state(&mut guard);
                (Some(p), true)
            } else {
                // During intentional `Draining` shutdown, `graceful_shutdown_blocking` owns reaping.
                let draining = matches!(guard.phase, SupervisorPhase::Draining);
                (None, !draining)
            }
        };
        if should_reap {
            failed.kill_and_reap_blocking(err);
        }
        drop(prev);
    }

    /// Invoked from async Tokio tasks (`call`, heartbeat watchdog). Performs instant non-blocking
    /// termination, updates supervisor state outside any blocking drop, and offloads OS reaping.
    async fn handle_worker_failure_async(&self, failed: &Arc<LiveWorker>, err: WireErrorPayload) {
        failed.kill_fast(err.clone());
        let prev = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let is_current = matches!(
                &guard.phase,
                SupervisorPhase::Ready(cur) if Arc::ptr_eq(cur, failed)
            );
            if is_current {
                let p = std::mem::replace(&mut guard.phase, SupervisorPhase::Idle);
                self.transition_to_failure_state(&mut guard);
                p.into_worker()
            } else {
                None
            }
        };
        let target = prev.unwrap_or_else(|| Arc::clone(failed));
        self.reap_worker_async(target, err).await;
    }

    fn record_success(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.consecutive_failures = 0;
    }

    fn record_failure_locked(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(guard.phase, SupervisorPhase::Draining) {
            self.transition_to_failure_state(&mut guard);
        }
    }

    fn transition_to_failure_state(&self, guard: &mut SupervisorState) {
        let now = Instant::now();
        while let Some(&front) = guard.recent_failures.front() {
            if now.saturating_duration_since(front) > self.spec.restart_window {
                guard.recent_failures.pop_front();
            } else {
                break;
            }
        }
        guard.recent_failures.push_back(now);
        guard.consecutive_failures = guard.consecutive_failures.saturating_add(1);

        if self.spec.max_restarts_in_window > 0
            && guard.recent_failures.len() >= self.spec.max_restarts_in_window
        {
            let until = now.checked_add(self.spec.circuit_cooldown).unwrap_or(now);
            guard.phase = SupervisorPhase::Tripped { until };
            return;
        }

        let shift = guard.consecutive_failures.saturating_sub(1).min(8);
        let base_ms = u64::try_from(self.spec.backoff_base.as_millis()).unwrap_or(50);
        let max_ms = u64::try_from(self.spec.backoff_max.as_millis()).unwrap_or(2000);
        let delay_ms = base_ms.saturating_mul(1u64 << shift).min(max_ms);
        let next_attempt_at = now
            .checked_add(Duration::from_millis(delay_ms))
            .unwrap_or(now);
        guard.phase = SupervisorPhase::Backoff { next_attempt_at };
    }
}

impl Drop for WorkerSupervisor {
    fn drop(&mut self) {
        self.shutdown_cancel.cancel();
        let active = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut guard.phase, SupervisorPhase::Draining).into_worker()
        };
        if let Some(worker) = active {
            worker.kill_and_reap_blocking(WireErrorPayload::host_lifecycle(
                "unknown",
                "worker supervisor dropped",
            ));
        }
    }
}

/// Single source of truth composing launcher-provided capabilities with host-guaranteed
/// supervision primitives (`env_filtered`, `ManagedChild` process-tree / job-limits / Win32 UI).
fn merge_host_sandbox_capabilities(
    mut caps: SandboxCapabilities,
    spec: &WorkerSpec,
    post_managed: Option<(&ManagedChild, bool)>,
) -> SandboxCapabilities {
    caps.env_filtered = caps.env_filtered || !spec.inherit_all_env;
    match post_managed {
        None => {
            caps.process_tree_isolated = caps.process_tree_isolated || cfg!(unix) || cfg!(windows);
            caps.resource_limits_applied = caps.resource_limits_applied
                || (cfg!(windows) && spec.job_limits.has_explicit_limits());
            caps.ui_isolated = caps.ui_isolated || (cfg!(windows) && spec.sandbox.deny_ui_access);
        }
        Some((managed, ui_applied)) => {
            caps.process_tree_isolated = caps.process_tree_isolated || managed.is_tree_isolated();
            caps.resource_limits_applied = caps.resource_limits_applied
                || (spec.job_limits.has_explicit_limits() && managed.has_job_limits());
            caps.ui_isolated = caps.ui_isolated || ui_applied;
        }
    }
    caps
}

fn cancel_payload(caller_cancel: &CancelToken, certainty: &'static str) -> WireErrorPayload {
    if caller_cancel.is_cancelled() {
        WireErrorPayload::host_cancel(certainty, "remote worker call cancelled by caller")
    } else {
        WireErrorPayload::host_lifecycle(certainty, "remote worker provider is unloading")
    }
}

fn normalize_resolved_path(path: &Path) -> Option<PathBuf> {
    if !path.is_file() {
        return None;
    }
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    let canonical = strip_windows_verbatim_prefix(&canonical);
    Some(canonical)
}

fn try_resolve_candidate(path: &Path) -> Option<PathBuf> {
    if let Some(found) = normalize_resolved_path(path) {
        return Some(found);
    }
    #[cfg(windows)]
    if path.extension().is_none() {
        if let Some(found) = normalize_resolved_path(&path.with_extension("exe")) {
            return Some(found);
        }
    }
    None
}

/// Resolve the worker binary path identically for both SHA-256 verification and `Command::new`
/// (resolving relative paths against `cwd`, searching filtered `PATH` for bare command names,
/// and appending `.exe` on Windows when missing).
pub(crate) fn resolve_worker_binary_path(
    binary_path: &Path,
    cwd: &Path,
    inherit_all_env: bool,
    env_allowlist: &[String],
) -> Option<PathBuf> {
    if binary_path.as_os_str().is_empty() {
        return None;
    }
    let is_bare_command = binary_path.components().count() == 1
        && matches!(binary_path.components().next(), Some(Component::Normal(_)));
    if !is_bare_command {
        let candidate = if binary_path.is_absolute() {
            binary_path.to_path_buf()
        } else {
            let clean_cwd = strip_windows_verbatim_prefix(cwd);
            clean_cwd.join(binary_path)
        };
        return try_resolve_candidate(&candidate);
    }

    let path_allowed =
        inherit_all_env || is_allowed_env_name(std::ffi::OsStr::new("PATH"), env_allowlist);
    if !path_allowed {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if let Some(found) = try_resolve_candidate(&dir.join(binary_path)) {
            return Some(found);
        }
    }
    None
}

fn build_worker_command(spec: &WorkerSpec, executable: &Path) -> Command {
    let mut cmd = Command::new(executable);
    cmd.args(&spec.args);
    let clean_cwd = strip_windows_verbatim_prefix(&spec.cwd);
    cmd.current_dir(clean_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    apply_filtered_env(&mut cmd, spec.inherit_all_env, &spec.env_allowlist);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os_job::default_safe_env_allowlist;
    use crate::transport::FrameWriter;
    use serde_json::json;

    #[test]
    fn resolve_worker_binary_path_uses_spec_cwd_and_windows_exe_suffix() {
        let dir = std::env::temp_dir().join(format!(
            "cordis-resolve-bin-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sub = dir.join("bin");
        std::fs::create_dir_all(&sub).unwrap();
        let file_name = if cfg!(windows) {
            "my_worker.exe"
        } else {
            "my_worker"
        };
        let target = sub.join(file_name);
        std::fs::write(&target, b"dummy").unwrap();

        let query = Path::new("bin/my_worker");
        let resolved =
            resolve_worker_binary_path(query, &dir, false, &default_safe_env_allowlist())
                .expect("must resolve relative to spec.cwd");
        let expected = strip_windows_verbatim_prefix(&std::fs::canonicalize(&target).unwrap());
        assert_eq!(resolved, expected);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_frame_bytes_is_clamped_and_queue_overflow_does_not_mark_broken() {
        let mut spec = WorkerSpec::new(
            PathBuf::from("nonexistent"),
            std::env::temp_dir(),
            default_safe_env_allowlist(),
        );
        spec.max_frame_bytes = usize::MAX;
        let sup = WorkerSupervisor::new(spec, Value::Null);
        assert_eq!(sup.spec.max_frame_bytes, MAX_ALLOWED_FRAME_BYTES);

        let writer = FrameWriter::new(1024, WireErrorCodes::default());
        for i in 1..=256u64 {
            writer
                .send_frame(&HostToWorker::Req {
                    id: i,
                    method: "echo".to_string(),
                    args: json!({}),
                    deadline_ms: None,
                    correlation_id: None,
                    caller: None,
                    call_id: None,
                    parent_call_id: None,
                })
                .expect("enqueue within cap");
        }
        let err = writer
            .send_frame(&HostToWorker::Req {
                id: 257,
                method: "echo".to_string(),
                args: json!({}),
                deadline_ms: None,
                correlation_id: None,
                caller: None,
                call_id: None,
                parent_call_id: None,
            })
            .expect_err("257th queued request must trigger Overloaded");
        match err {
            SendFrameError::Overloaded(payload) => {
                assert_eq!(payload.category, "capacity");
                assert_eq!(payload.certainty, "not_executed");
            }
            SendFrameError::Broken(payload) => {
                panic!("queue full must not be classified as Broken: {payload:?}");
            }
        }
        assert_eq!(
            writer.cancel_request(256, "host_cancel".to_string()),
            CancelDisposition::ExcisedBeforeSend
        );
        assert_eq!(
            writer.cancel_request(999, "host_cancel".to_string()),
            CancelDisposition::DispatchedToWorker
        );
    }

    #[test]
    fn update_config_paths_handles_nested_dot_paths_and_rejects_invalid_paths_atomically() {
        let spec = WorkerSpec::new(
            std::env::temp_dir().join("dummy-worker"),
            std::env::temp_dir(),
            default_safe_env_allowlist(),
        );
        let sup = WorkerSupervisor::new(
            spec,
            json!({
                "timeout": 10,
                "nested": { "keep": true, "limit": 5 }
            }),
        );
        sup.update_config_paths(&[
            ("timeout".to_string(), json!(20)),
            ("nested.limit".to_string(), json!(99)),
            ("deep.a.b".to_string(), json!("ok")),
            (" ".to_string(), json!(2)),
        ])
        .expect("valid flat, nested, and whitespace paths");

        let err = sup
            .update_config_paths(&[
                ("timeout".to_string(), json!(999)),
                ("a..b".to_string(), json!(1)),
            ])
            .expect_err("invalid path must reject atomically");
        assert_eq!(err.code, "process.invalid_config_path");
        assert_eq!(err.certainty, "not_executed");

        let overlap_err = sup
            .update_config_paths(&[
                ("timeout".to_string(), json!(888)),
                ("nested".to_string(), json!({})),
                ("nested.limit".to_string(), json!(1)),
            ])
            .expect_err("overlapping parent/child paths must reject atomically");
        assert_eq!(overlap_err.code, "process.invalid_config_path");
        assert_eq!(overlap_err.certainty, "not_executed");

        let latest = sup
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest_config
            .clone();
        assert_eq!(latest["timeout"], json!(20));
        assert_eq!(latest["nested"]["keep"], json!(true));
        assert_eq!(latest["nested"]["limit"], json!(99));
        assert_eq!(latest["deep"]["a"]["b"], json!("ok"));
        assert_eq!(latest[" "], json!(2));
    }

    #[test]
    fn merge_host_sandbox_capabilities_is_symmetric_across_pre_and_post_launch() {
        let mut spec = WorkerSpec::new(
            std::env::temp_dir().join("dummy-worker"),
            std::env::temp_dir(),
            default_safe_env_allowlist(),
        );
        spec.sandbox = SandboxPolicy::strict().with_deny_ui_access(true);
        let launcher = DefaultProcessLauncher;
        let pre = super::merge_host_sandbox_capabilities(
            launcher.supported_capabilities(&spec.sandbox),
            &spec,
            None,
        );
        assert!(pre.env_filtered);
        assert!(pre.process_tree_isolated);
        assert_eq!(pre.ui_isolated, cfg!(windows));
        assert!(!pre.resource_limits_applied);
    }
}
