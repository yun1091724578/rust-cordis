//! `rust-cordis-process`: Out-of-process Tier-3 supervised subprocess carrier for Cordis.
//!
//! Built strictly on top of `rust-cordis-core` (zero changes to `core` or `abi`), providing:
//! - Generic NDJSON stdio framing (`wire` / `transport`) with bounded line reads and priority
//!   control-plane frames (`Ping`/`Cancel`/`Shutdown`);
//! - Supervised child lifecycle (`WorkerSupervisor`) with cleared env + secret filtering,
//!   Windows Job Object / Unix process-group tree kill & resource caps (`os_job`), SHA-256
//!   binary pinning, exponential backoff, and circuit breaking;
//! - Generic `ExternService` + `Plugin` wrappers (`ProcessService` / `ProcessPlugin`) with
//!   optional zero-dependency IO JSON Schema validation (`MethodIoSchema`).

#[cfg(feature = "host")]
pub mod blocking;
#[cfg(feature = "host")]
pub mod os_job;
#[cfg(feature = "host")]
pub mod sandbox;
pub mod schema;
#[cfg(feature = "host")]
pub mod service;
#[cfg(feature = "host")]
pub mod supervisor;
#[cfg(feature = "host")]
mod transport;
pub mod wire;
pub mod worker;

#[cfg(feature = "host")]
pub use blocking::{run_blocking_io, BlockingError};
#[cfg(feature = "host")]
pub use os_job::{
    apply_filtered_env, default_safe_env_allowlist, is_allowed_env_name, is_sensitive_env_name,
    kill_process_tree, strip_windows_verbatim_prefix, JobLimits, ManagedChild,
};
#[cfg(feature = "host")]
pub use sandbox::{
    DefaultProcessLauncher, LaunchedProcess, ProcessLauncher, SandboxCapabilities,
    SandboxEnforcement, SandboxPolicy,
};
pub use schema::{validate_json_schema, validate_json_schema_definition, MethodIoSchema};
#[cfg(feature = "host")]
pub use service::{ProcessPlugin, ProcessService, ProcessServiceConfig};
#[cfg(feature = "host")]
pub use supervisor::{
    WorkerCallMeta, WorkerSpec, WorkerSupervisor, DEFAULT_BACKOFF_BASE_MS, DEFAULT_BACKOFF_MAX_MS,
    DEFAULT_CIRCUIT_COOLDOWN_MS, DEFAULT_HANDSHAKE_TIMEOUT_MS, DEFAULT_HEARTBEAT_INTERVAL_MS,
    DEFAULT_HEARTBEAT_TIMEOUT_MS, DEFAULT_MAX_RESTARTS_IN_WINDOW, DEFAULT_RESTART_WINDOW_MS,
    DEFAULT_SHUTDOWN_GRACE_MS,
};
pub use wire::{
    read_bounded_line, sha256_file_hex, BoundedLine, HostToWorker, WireCallerIdentity,
    WireErrorCodes, WireErrorPayload, WorkerHello, WorkerToHost, CAPABILITY_STREAM,
    DEFAULT_MAX_FRAME_BYTES, DEFAULT_WIRE_PROTOCOL_VERSION, MAX_ALLOWED_FRAME_BYTES,
};
pub use worker::{run_stdio_worker, run_stdio_worker_io, StdioWorkerHandler, WorkerRequest};
