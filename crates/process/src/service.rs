//! Generic `ExternService` and `Plugin` wrappers for out-of-process T3 workers.

use crate::schema::{validate_json_schema, MethodIoSchema};
use crate::supervisor::{WorkerCallMeta, WorkerSpec, WorkerSupervisor};
use crate::wire::{WireCallerIdentity, WireErrorPayload};
use cordis_core::{
    BoxFuture, CallContext, Config, Ctx, Dyn, Error, ErrorPayload, ExternService, Inject, Plugin,
    Result, StreamSink, STREAM_WINDOW,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Configuration describing a generic T3 worker-backed Cordis service (`<service>@<version>`).
#[derive(Debug, Clone)]
pub struct ProcessServiceConfig {
    pub service: String,
    pub version: u32,
    pub methods: Vec<String>,
    pub spec: WorkerSpec,
    pub initial_config: Value,
    pub trace_native_calls: bool,
    pub eager_start: bool,
    pub default_deadline_ms: Option<u64>,
    pub stream_window: usize,
    pub io_schemas: BTreeMap<String, MethodIoSchema>,
}

impl ProcessServiceConfig {
    pub fn new(service: impl Into<String>, version: u32, spec: WorkerSpec) -> Self {
        Self {
            service: service.into(),
            version,
            methods: Vec::new(),
            spec,
            initial_config: Value::Null,
            trace_native_calls: true,
            eager_start: false,
            default_deadline_ms: None,
            stream_window: STREAM_WINDOW,
            io_schemas: BTreeMap::new(),
        }
    }

    pub fn with_methods<I, S>(mut self, methods: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.methods = methods.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_initial_config(mut self, config: Value) -> Self {
        self.initial_config = config;
        self
    }

    pub fn with_trace_native_calls(mut self, enabled: bool) -> Self {
        self.trace_native_calls = enabled;
        self
    }

    pub fn with_eager_start(mut self, eager: bool) -> Self {
        self.eager_start = eager;
        self
    }

    pub fn with_default_deadline_ms(mut self, deadline_ms: Option<u64>) -> Self {
        self.default_deadline_ms = deadline_ms;
        self
    }

    pub fn with_stream_window(mut self, window: usize) -> Self {
        self.stream_window = window.max(1);
        self
    }

    pub fn with_method_schema(mut self, method: impl Into<String>, schema: MethodIoSchema) -> Self {
        self.io_schemas.insert(method.into(), schema);
        self
    }

    pub fn service_key(&self) -> String {
        format!("{}@{}", self.service, self.version)
    }
}

/// Generic T3 `ExternService` delegating `call(...)` over NDJSON stdio to [`WorkerSupervisor`].
pub struct ProcessService {
    service: String,
    version: u32,
    methods: Vec<String>,
    trace_native_calls: bool,
    default_deadline_ms: Option<u64>,
    stream_window: usize,
    io_schemas: BTreeMap<String, MethodIoSchema>,
    supervisor: Arc<WorkerSupervisor>,
}

impl ProcessService {
    pub fn new(
        cfg: &ProcessServiceConfig,
        supervisor: Arc<WorkerSupervisor>,
        _config: Value,
    ) -> Self {
        Self {
            service: cfg.service.clone(),
            version: cfg.version,
            methods: cfg.methods.clone(),
            trace_native_calls: cfg.trace_native_calls,
            default_deadline_ms: cfg.default_deadline_ms,
            stream_window: cfg.stream_window.max(1),
            io_schemas: cfg.io_schemas.clone(),
            supervisor,
        }
    }

    fn preflight_call(&self, method: &str, args: &Config) -> Result<Option<Value>> {
        if !self.has_method(method) {
            return Err(Box::new(
                ErrorPayload::new(format!(
                    "service `{}` has no method `{method}`",
                    self.service
                ))
                .with_code("process.unknown_method")
                .with_category("protocol")
                .with_certainty("not_executed")
                .with_retry("never"),
            ) as Error);
        }
        if let Some(input_schema) = self.io_schemas.get(method).and_then(|s| s.input.as_ref()) {
            if let Err(detail) = validate_json_schema(input_schema, args) {
                return Err(Box::new(
                    ErrorPayload::new(format!(
                        "input schema validation failed for `{method}`: {detail}"
                    ))
                    .with_code("process.schema_violation")
                    .with_category("protocol")
                    .with_certainty("not_executed")
                    .with_retry("never"),
                ) as Error);
            }
        }
        Ok(self.io_schemas.get(method).and_then(|s| s.output.clone()))
    }

    fn build_call_meta(&self, call_ctx: &CallContext) -> WorkerCallMeta {
        WorkerCallMeta {
            deadline_ms: self.default_deadline_ms,
            correlation_id: call_ctx.correlation_id().map(str::to_string),
            caller: Some(WireCallerIdentity::from(call_ctx.caller())),
            call_id: (call_ctx.call_id() != 0).then_some(call_ctx.call_id()),
            parent_call_id: (call_ctx.parent_call_id() != 0).then_some(call_ctx.parent_call_id()),
        }
    }

    pub fn supervisor(&self) -> &Arc<WorkerSupervisor> {
        &self.supervisor
    }

    pub fn reconfigure(&self, next_config: Value) -> std::result::Result<(), WireErrorPayload> {
        self.supervisor.reconfigure(next_config)
    }

    pub fn update_config_paths(&self, values: &[(String, Config)]) -> Result<()> {
        self.supervisor
            .update_config_paths(values)
            .map_err(|e| e.to_cordis_error())
    }
}

impl ExternService for ProcessService {
    fn service(&self) -> &str {
        &self.service
    }

    fn version(&self) -> u32 {
        self.version
    }

    fn methods(&self) -> Vec<String> {
        self.methods.clone()
    }

    fn has_method(&self, method: &str) -> bool {
        self.methods.is_empty() || self.methods.iter().any(|m| m == method)
    }

    fn trace_native_calls(&self) -> bool {
        self.trace_native_calls
    }

    fn is_async_stream(&self) -> bool {
        true
    }

    fn stream_window(&self) -> usize {
        self.stream_window
    }

    fn call(
        &self,
        call_ctx: CallContext,
        method: String,
        args: Config,
    ) -> BoxFuture<Result<Config>> {
        let output_schema = match self.preflight_call(&method, &args) {
            Ok(schema) => schema,
            Err(err) => return Box::pin(async move { Err(err) }),
        };

        let supervisor = Arc::clone(&self.supervisor);
        let meta = self.build_call_meta(&call_ctx);

        Box::pin(async move {
            let cancel = call_ctx.cancel().clone();
            let caller_cancel = call_ctx.caller_cancel().clone();
            let (outcome, worker_sha) = supervisor
                .call_with_meta(&method, args, meta, &cancel, &caller_cancel)
                .await;
            if let Some(sha) = worker_sha {
                call_ctx.record_variant_sha256(sha);
            }
            let reply = outcome.map_err(|e| e.to_cordis_error())?;

            if let Some(schema) = output_schema.as_ref() {
                if let Err(detail) = validate_json_schema(schema, &reply) {
                    return Err(Box::new(
                        ErrorPayload::new(format!(
                            "output schema validation failed for `{method}`: {detail}"
                        ))
                        .with_code("process.schema_violation")
                        .with_category("protocol")
                        .with_certainty("reported")
                        .with_retry("never"),
                    ) as Error);
                }
            }
            Ok(reply)
        })
    }

    fn call_stream(
        &self,
        call_ctx: CallContext,
        method: String,
        args: Config,
        sink: StreamSink,
    ) -> BoxFuture<Result<()>> {
        let output_schema = match self.preflight_call(&method, &args) {
            Ok(schema) => schema,
            Err(err) => return Box::pin(async move { Err(err) }),
        };

        let supervisor = Arc::clone(&self.supervisor);
        let meta = self.build_call_meta(&call_ctx);
        let window = self.stream_window;

        Box::pin(async move {
            let cancel = call_ctx.cancel().clone();
            let caller_cancel = call_ctx.caller_cancel().clone();
            let (outcome, worker_sha) = supervisor
                .call_stream(
                    &method,
                    args,
                    meta,
                    sink,
                    output_schema.as_ref(),
                    window,
                    &cancel,
                    &caller_cancel,
                )
                .await;
            if let Some(sha) = worker_sha {
                call_ctx.record_variant_sha256(sha);
            }
            outcome.map_err(|e| e.to_cordis_error())
        })
    }
}

/// Generic Cordis [`Plugin`] mounting a [`ProcessService`] for a [`WorkerSupervisor`] subprocess.
pub struct ProcessPlugin {
    plugin_name: String,
    cfg: ProcessServiceConfig,
    inject: Inject,
    optional_inject: Vec<String>,
    volatile_paths: Vec<String>,
}

impl ProcessPlugin {
    pub fn new(plugin_name: impl Into<String>, cfg: ProcessServiceConfig) -> Self {
        Self {
            plugin_name: plugin_name.into(),
            cfg,
            inject: Inject::default(),
            optional_inject: Vec::new(),
            volatile_paths: Vec::new(),
        }
    }

    pub fn with_inject(mut self, inject: Inject) -> Self {
        self.inject = inject;
        self
    }

    pub fn with_optional_inject<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.optional_inject = keys.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_volatile_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.volatile_paths = paths.into_iter().map(Into::into).collect();
        self
    }
}

impl Plugin for ProcessPlugin {
    fn name(&self) -> &str {
        &self.plugin_name
    }

    fn inject(&self) -> Inject {
        self.inject.clone()
    }

    fn optional_inject(&self) -> Vec<String> {
        self.optional_inject.clone()
    }

    fn provision(&self) -> Vec<String> {
        vec![self.cfg.service_key()]
    }

    fn volatile_paths(&self) -> Vec<String> {
        self.volatile_paths.clone()
    }

    fn apply_volatile(&self, ctx: &Ctx, values: &[(String, Config)]) -> Result<()> {
        let key = self.cfg.service_key();
        let dyn_val = ctx.require(&key)?;
        let svc = dyn_val
            .downcast::<ProcessService>()
            .ok_or_else(|| -> Error {
                format!("service `{key}` is not a ProcessService").into()
            })?;
        svc.update_config_paths(values)
    }

    fn apply(&self, ctx: Ctx, config: Config) -> BoxFuture<Result<()>> {
        let cfg = self.cfg.clone();
        Box::pin(async move {
            for (method, schema) in &cfg.io_schemas {
                if let Err(detail) = schema.validate_definition() {
                    return Err(Box::new(
                        ErrorPayload::new(format!(
                            "invalid IO schema for method `{method}`: {detail}"
                        ))
                        .with_code("process.invalid_schema")
                        .with_category("protocol")
                        .with_certainty("not_executed")
                        .with_retry("never"),
                    ) as Error);
                }
            }
            let effective_cfg = if config.is_null() {
                cfg.initial_config.clone()
            } else {
                config
            };
            let supervisor = WorkerSupervisor::new(cfg.spec.clone(), effective_cfg.clone());
            supervisor.attach_to_fiber(&ctx)?;

            if cfg.eager_start {
                let cancel = ctx.generation_cancel_token();
                supervisor
                    .ensure_ready(&cancel)
                    .await
                    .map_err(|e| e.to_cordis_error())?;
            }

            let service = Arc::new(ProcessService::new(&cfg, supervisor, effective_cfg));
            let dyn_service = Dyn::shared(Arc::clone(&service)).with_adapter(service);
            ctx.provide(&cfg.service_key(), dyn_service)?;
            Ok(())
        })
    }
}
