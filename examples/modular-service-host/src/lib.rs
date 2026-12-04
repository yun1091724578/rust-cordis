//! Non-agent single-process modular service host combining:
//! - T1 `#[cordis::service]` (`kv@1`, `policy@1`, `gateway@1`)
//! - `volatile_paths` hot config update (`policy@1` `max_value_bytes`)
//! - T3 `rust-cordis-process` supervised worker (`compute@1` + `MethodIoSchema`)
//! - Multi-hop `scope_correlation` + `TraceSink` attribution

use cordis::{CallContext, ErrorPayload};
use cordis_core::{scope_correlation, BoxFuture, CallOptions, Config, Ctx, Inject, Plugin, Result};
use cordis_process::{
    default_safe_env_allowlist, MethodIoSchema, ProcessPlugin, ProcessServiceConfig,
    WireErrorCodes, WorkerSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

// ============================================================================
// 1. T1 `kv@1` service
// ============================================================================

#[cordis::service(name = "kv", version = 1, trace_native_calls = true)]
pub trait KvContract {
    async fn put(
        &self,
        ctx: CallContext,
        key: String,
        value: String,
    ) -> std::result::Result<bool, ErrorPayload>;
    async fn get(
        &self,
        ctx: CallContext,
        key: String,
    ) -> std::result::Result<Option<String>, ErrorPayload>;
    async fn delete(
        &self,
        ctx: CallContext,
        key: String,
    ) -> std::result::Result<bool, ErrorPayload>;
}

#[derive(Default)]
pub struct KvService {
    store: RwLock<HashMap<String, String>>,
}

#[cordis::service_impl]
impl KvContract for KvService {
    async fn put(
        &self,
        _ctx: CallContext,
        key: String,
        value: String,
    ) -> std::result::Result<bool, ErrorPayload> {
        let mut guard = self.store.write().unwrap_or_else(|e| e.into_inner());
        Ok(guard.insert(key, value).is_some())
    }

    async fn get(
        &self,
        _ctx: CallContext,
        key: String,
    ) -> std::result::Result<Option<String>, ErrorPayload> {
        let guard = self.store.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(&key).cloned())
    }

    async fn delete(
        &self,
        _ctx: CallContext,
        key: String,
    ) -> std::result::Result<bool, ErrorPayload> {
        let mut guard = self.store.write().unwrap_or_else(|e| e.into_inner());
        Ok(guard.remove(&key).is_some())
    }
}

pub struct KvPlugin;

impl Plugin for KvPlugin {
    fn name(&self) -> &str {
        "modular-kv"
    }

    fn provision(&self) -> Vec<String> {
        vec!["kv@1".to_string()]
    }

    fn apply(&self, ctx: Ctx, _config: Config) -> BoxFuture<Result<()>> {
        Box::pin(async move {
            KvContractService::provide(&ctx, Arc::new(KvService::default()))?;
            Ok(())
        })
    }
}

// ============================================================================
// 2. T1 `policy@1` service with `volatile_paths` hot-update
// ============================================================================

#[cordis::service(name = "policy", version = 1, trace_native_calls = true)]
pub trait PolicyContract {
    async fn check(
        &self,
        ctx: CallContext,
        payload_len: usize,
    ) -> std::result::Result<bool, ErrorPayload>;
    async fn current_limit(&self) -> std::result::Result<usize, ErrorPayload>;
}

pub struct PolicyService {
    max_value_bytes: Arc<RwLock<usize>>,
}

impl PolicyService {
    pub fn new(max_value_bytes: Arc<RwLock<usize>>) -> Self {
        Self { max_value_bytes }
    }
}

#[cordis::service_impl]
impl PolicyContract for PolicyService {
    async fn check(
        &self,
        _ctx: CallContext,
        payload_len: usize,
    ) -> std::result::Result<bool, ErrorPayload> {
        let limit = *self
            .max_value_bytes
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if payload_len > limit {
            return Err(ErrorPayload::new(format!(
                "payload length {payload_len} exceeds policy limit {limit}"
            ))
            .with_code("policy.limit_exceeded")
            .with_category("business")
            .with_certainty("reported")
            .with_retry("never"));
        }
        Ok(true)
    }

    async fn current_limit(&self) -> std::result::Result<usize, ErrorPayload> {
        Ok(*self
            .max_value_bytes
            .read()
            .unwrap_or_else(|e| e.into_inner()))
    }
}

pub struct PolicyPlugin {
    max_value_bytes: Arc<RwLock<usize>>,
}

impl Default for PolicyPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl PolicyPlugin {
    pub fn new() -> Self {
        Self {
            max_value_bytes: Arc::new(RwLock::new(1024)),
        }
    }
}

impl Plugin for PolicyPlugin {
    fn name(&self) -> &str {
        "modular-policy"
    }

    fn provision(&self) -> Vec<String> {
        vec!["policy@1".to_string()]
    }

    fn volatile_paths(&self) -> Vec<String> {
        vec!["max_value_bytes".to_string()]
    }

    fn apply_volatile(&self, _ctx: &Ctx, values: &[(String, Config)]) -> Result<()> {
        for (path, val) in values {
            if path == "max_value_bytes" {
                let next = val
                    .as_u64()
                    .ok_or_else(|| "max_value_bytes must be a positive integer".to_string())?;
                *self
                    .max_value_bytes
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = next as usize;
            }
        }
        Ok(())
    }

    fn apply(&self, ctx: Ctx, config: Config) -> BoxFuture<Result<()>> {
        let limit = Arc::clone(&self.max_value_bytes);
        Box::pin(async move {
            let max_bytes = config
                .get("max_value_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(1024) as usize;
            *limit.write().unwrap_or_else(|e| e.into_inner()) = max_bytes;
            PolicyContractService::provide(&ctx, Arc::new(PolicyService::new(limit)))?;
            Ok(())
        })
    }
}

// ============================================================================
// 3. T3 `compute@1` plugin factory (`rust-cordis-process` + `MethodIoSchema`)
// ============================================================================

pub fn compute_process_plugin(worker_path: PathBuf) -> ProcessPlugin {
    let cwd = worker_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(std::env::temp_dir);
    let mut spec = WorkerSpec::new(worker_path, cwd, default_safe_env_allowlist());
    spec.error_codes = WireErrorCodes {
        unavailable: "compute.unavailable".to_string(),
        disconnected: "compute.disconnected".to_string(),
        protocol: "compute.protocol".to_string(),
    };
    let transform_schema = MethodIoSchema {
        input: Some(json!({
            "type": "object",
            "required": ["text"],
            "additionalProperties": false,
            "properties": {
                "text": { "type": "string" }
            }
        })),
        output: Some(json!({
            "type": "object",
            "required": ["transformed", "len"],
            "properties": {
                "transformed": { "type": "string" },
                "len": { "type": "integer" }
            }
        })),
    };
    let cfg = ProcessServiceConfig::new("compute", 1, spec)
        .with_methods(["transform", "crash"])
        .with_method_schema("transform", transform_schema);
    ProcessPlugin::new("modular-compute", cfg)
}

// ============================================================================
// 4. T1 `gateway@1` orchestrator (`policy@1` -> `compute@1` -> `kv@1`)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayReply {
    pub key: String,
    pub stored: String,
    pub len: usize,
}

#[cordis::service(name = "gateway", version = 1, trace_native_calls = true)]
pub trait GatewayContract {
    async fn handle(
        &self,
        ctx: CallContext,
        req_id: String,
        key: String,
        text: String,
    ) -> std::result::Result<GatewayReply, ErrorPayload>;
}

pub struct GatewayService {
    ctx: Ctx,
}

#[cordis::service_impl]
impl GatewayContract for GatewayService {
    async fn handle(
        &self,
        call_ctx: CallContext,
        req_id: String,
        key: String,
        text: String,
    ) -> std::result::Result<GatewayReply, ErrorPayload> {
        let ctx = self.ctx.clone();
        let cancel = call_ctx.cancel().clone();
        scope_correlation(req_id, async move {
            ctx.call_iface_with(
                "policy@1",
                1,
                "check",
                json!([text.len()]),
                CallOptions::new().with_cancel(cancel.clone()),
            )
            .await
            .map_err(|e| ErrorPayload::new(e.to_string()).with_code("gateway.policy_failed"))?;

            let computed = ctx
                .call_iface_with(
                    "compute@1",
                    1,
                    "transform",
                    json!({ "text": text }),
                    CallOptions::new().with_cancel(cancel.clone()),
                )
                .await
                .map_err(|e| {
                    ErrorPayload::new(e.to_string()).with_code("gateway.compute_failed")
                })?;

            let stored = computed["transformed"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let len = computed["len"].as_u64().unwrap_or(0) as usize;

            ctx.call_iface_with(
                "kv@1",
                1,
                "put",
                json!([key, stored]),
                CallOptions::new().with_cancel(cancel),
            )
            .await
            .map_err(|e| ErrorPayload::new(e.to_string()).with_code("gateway.kv_failed"))?;

            Ok(GatewayReply { key, stored, len })
        })
        .await
    }
}

pub struct GatewayPlugin;

impl Plugin for GatewayPlugin {
    fn name(&self) -> &str {
        "modular-gateway"
    }

    fn inject(&self) -> Inject {
        Inject::of(&["kv@1", "policy@1", "compute@1"])
    }

    fn provision(&self) -> Vec<String> {
        vec!["gateway@1".to_string()]
    }

    fn apply(&self, ctx: Ctx, _config: Config) -> BoxFuture<Result<()>> {
        Box::pin(async move {
            let svc = Arc::new(GatewayService { ctx: ctx.clone() });
            GatewayContractService::provide(&ctx, svc)?;
            Ok(())
        })
    }
}
