# 发布清单与门禁

## 可发布 crate 与发布顺序

按依赖顺序发布到 crates.io（`cordis-components`、`cordis-cli` 与 `examples/*` 保持 `publish = false`）：

1. `rust-cordis-abi`
2. `rust-cordis-core`
3. `rust-cordis-macros`
4. `rust-cordis-host`
5. `rust-cordis-process`
6. `rust-cordis-sdk`（库名 `cordis`）

## 版本摘要

- **`0.2.2`**（tag `v0.2.2`）：
  - **拦截器逆序解退与统一 Span 追踪**：`rust-cordis-core` 仅对实际进入的 `before_call` 拦截器执行逆序 `after_call` 解退，无 `TraceSink` 场景与 `spawn_native_task` 失败分支均保留完整 Span 树与 `LifecycleUnavailable` trace 归因。
  - **T3 流控信用合并与背压健壮性**：`rust-cordis-process` 新增 `O(1)` 合并的 `FrameWriter::send_stream_credit` 与统一取消/信用清理（`excise_unsent_request_and_clear_credits`）、`call_stream` 信用发送失败无损排空，以及 `worker.rs` 超大错误响应降级。
  - **Schema SSOT、Volatile 路径对等与架构守卫加固**：`validate_json_schema` 统一前置调用 `validate_json_schema_definition`（对未访问子 schema fail-closed，同时保留 nullable/可选属性合法定义），`WorkerSupervisor::update_config_paths` 统一复用 `cordis_core::validate_volatile_paths` 并支持嵌套点路径原子更新，`DefaultProcessLauncher::supported_capabilities` 与启动前后能力合并保持对称，`xtask arch` 扩展支持 `[target.<cfg>.dependencies]`、子表与 dotted key 守卫。
- **`0.2.1`**（tag `v0.2.1`，详见 [ADR 0014](adr/0014-carrier-unified-pipeline-span-tree-interceptors-and-t3-parity.md)）：
  - **内核自有 Call Span 树与统一调用管线**：`rust-cordis-core` 新增 `current_call_id`、`enter_call_span`、`scope_call_span`、`CallContext::{call_id, parent_call_id}`，并在 `ScopedTaskFuture`（`Ctx::spawn_scoped`）自动继承父 Span 与 `correlation_id`；`call_iface_with` 与 `call_iface_stream_with` 收口到共享 `prepare_iface_call` 与统一 `CallSettlementGuard`（支持可失败 `spawn_native_task` 所有权交接）；T2 `rust-cordis-host` 移除私有 `CALL_SCOPE` 并统一复用内核 Span 作用域。
  - **Fail-Closed `CallInterceptor` 链**：`App::add_call_interceptor` 支持顺序异步 `before_call`（`Allow` / `AllowWithArgs` / `Deny(ErrorPayload)`，监听 `CancelToken` 即时取消并隔离同步/异步 panic 为 `interceptor_panic`）与逆序 `after_call`（含 Future `drop`/超时兜底）。
  - **T3 载体全对等流式与 Span 透传**：`rust-cordis-process` 增量扩展 `"stream"` capability（`ReqStream` / `StreamCredit` / `StreamChunk` / `StreamEnd`）与 `call_id` / `parent_call_id` 透传，`ProcessService` 实现 `ExternService::call_stream`，新增 `InFlightGuard` RAII 取消安全守卫与 `worker.rs` 流期多路复用帧缓冲（`MAX_DEFERRED_FRAMES = 256`）及 `StreamAbortReason` 终态机，并对旧 worker 透明降级。
  - **显式 Fail-Closed 沙箱边界与 `ProcessLauncher`**：新增 `SandboxPolicy`（`SandboxEnforcement::{Advisory, Strict}`）、`SandboxCapabilities` 与可插拔 `ProcessLauncher` / `DefaultProcessLauncher`（Windows Win32 Job `JOB_OBJECT_UILIMIT_ALL`、Linux `PR_SET_NO_NEW_PRIVS`），启动前后双重校验，在 `Strict` 模式下对未实现能力 fail-closed 拒绝（`process.sandbox_unsupported`）。
- **`0.2.0`**（tag `v0.2.0`）：
  - **破坏性变更**：`TraceRecord` 标记为 `#[non_exhaustive]` 并新增 `pub variant_sha256: Option<Arc<str>>`、`TraceRecord::new` 与 `TraceRecord::with_variant_sha256`。
  - **跨载体归因与架构加固**：新增无锁 per-call `CallContext::{record_variant_sha256, variant_sha256}` 与 `ExternService::variant_sha256`，实现 T2 cdylib 与 T3 worker 每次调用的精确 `variant_sha256` 追踪归因；`rust-cordis-process` 拆分为 `default = ["host"]` 与零 Tokio 纯 `std` `worker` SDK；统一工作进程二进制规范化解析消除 check-vs-use 分裂；拆分 `SendFrameError::{Overloaded, Broken}` 隔离背压与断管；锁内原子排队 `reconfigure` / `update_config_paths`；`MethodIoSchema` 门禁对未支持 JSON Schema 关键字 fail-closed 拒绝；`xtask arch` 强化为严格下层依赖 DAG 守卫；新增 `examples/modular-service-host` 与 `examples/rsi-substrate` 阶段 4 T3 闭环。
- **`0.1.11`**（tag `v0.1.11`）：新增独立 T3 进程外监管载体 `rust-cordis-process`（基于 `rust-cordis-core` 零核心/ABI 改动：`cordis-process/1` NDJSON stdio、Job Object / 进程组树杀与凭据过滤、心跳/退避/熔断、可选零依赖 IO JSON Schema 门禁与 Rust/Python 示例 worker）。
- **`0.1.10`**（tag `v0.1.10`）：非破坏增量与修复——`#[cordis::service]` 支持 `CallContext`（含 `#[ctx]` 别名）、`#[stream]` + `StreamSink`（含 `#[sink]` 别名）、`trace_native_calls` 与 `stream_window`；修复无 `TraceSink` 时 T2 Pending 续延丢失 `correlation_id`；拆分 `abi`/`host` 模块边界并新增确定性 fuzz 测试与 CI `cargo-semver-checks` 硬门禁；清理过时文档与悬空 ADR 引用。
- **`0.1.9`**（tag `v0.1.9`，详见 [ADR 0013](adr/0013-declarative-capabilities-unified-errors-and-call-cancellation.md)）：三平面底座升级——声明式 `optional_inject` 与挂载后硬封闭（`OP_CAPABILITIES`）、`rust-cordis-abi` 纯数据 `ErrorPayload` 子集与单一 `TypeId` 统一错误、正交调用控制面 `CallContext` / `CallOptions` 与跨载体协作取消（`OP_CANCEL`）；`PluginDesc` / `HostApi` 二进制布局保持 100% 冻结。
- **`0.1.8`**（tag `v0.1.8`）：代次取消令牌 `generation_cancel_token`、`StreamErrorKind` / `fail_after_drain`、`ExternService::{stream_window, is_async_stream, trace_native_calls}` 与 `rust-cordis-sdk` 可选 `macros` feature。
- **`0.1.7`**（tag `v0.1.7`）：ABI 边界内存安全（Miri 零 UB）、`Fiber::unload` 幂等与生命周期收敛、per-App 策略下沉与三平台/1M-soak/dhat 验证闭环。
- **`0.1.6`**（tag `v0.1.6`）：`StreamSink::fail_error`、`Ctx::spawn_scoped`、三段停机预算 `CloseReport` / `ReloadReport`、行级启动策略与宿主绑定 `MethodAllowList`。
- **`0.1.3` – `0.1.5`**：首次发布 `rust-cordis-sdk`、跨 ABI `correlation_id` 传播、`ErrorPayload` 实现 `Display + Error`。

## 发布前门禁

- `cargo xtask ci`：格式检查、契约/API 清单/平台矩阵检查、`clippy -D warnings --all-features`、全量测试、doctest、demo 快照与真 DLL 消费者测试。
- `cargo xtask package-check`：在隔离目录用打包产物构建消费者并跑一次跨 ABI 服务调用（验证无本地 `path` 后门）。
- 平台实测快照见 [`docs/platform-matrix.md`](platform-matrix.md)；夜间 soak 见 [`.github/workflows/nightly-soak.yml`](../.github/workflows/nightly-soak.yml)。
- 许可证：`MIT OR Apache-2.0`（根目录 `LICENSE-MIT` / `LICENSE-APACHE`）。

### SemVer 与发版节奏红线

- **严禁在 `0.1.x` patch 版本破坏公开 trait/类型签名**：`0.1.9` 将 `ExternService::{call, call_stream}` 升级为接收 `CallContext` 属于破坏性签名变更，后续凡改公有 trait/类型/函数签名必须升 minor（`0.2.0`）并附带迁移说明（见 [ADR 0006](adr/0006-public-api-stability.md)）。
- **CI SemVer 门禁**：[`.github/workflows/ci.yml`](../.github/workflows/ci.yml) 的 `semver` job 对可发布库 crate（`rust-cordis-abi`、`rust-cordis-core`、`rust-cordis-host`、`rust-cordis-sdk`）执行 `cargo semver-checks check-release --all-features`，拦截未经 minor 升级的破坏性变更。
- **冻结无消费者驱动的高频 crates.io 发版**：在没有明确外部消费者需求或成组里程碑修复之前，不再高频向 crates.io 刷 `0.1.x` patch 版本。
