# ADR 0013：声明式能力模型、统一结构化错误与跨载体协作取消

- **状态**：已接受（2026-12-02；随三平面底座改造与全量回归测试一并落地）
- **日期**：2026-12-02
- **依据**：`docs/adr/0003-result-and-error-contract.md`、`docs/adr/0004-abi-error-evolution.md`、
  `docs/adr/0005-trust-model-and-plugin-source-boundary.md`、`docs/adr/0006-public-api-stability.md`、
  `docs/adr/0009-rsi-deployment-substrate.md`、`docs/adr/0011-correlation-id-propagation.md`
- **决定摘要**：一次性从底座解决 Tier-2 服务编排插件暴露的三类系统性缺口，**不新增 workspace crate、不保留历史债过渡双轨、不改动 `PluginDesc` / `HostApi` 二进制布局**：
  1. **能力与依赖模型平面**：`Plugin::optional_inject()` + `with_optional_inject` + `#[cordis::plugin(optional_inject(...))]`；挂载建表完成后对 `Fiber::add_inject` / `add_optional_inject` 硬封闭；T2 新增只读元数据操作码 `OP_CAPABILITIES = 8`（`handle = 0` 预挂载探测 `optionalInject` 与 `version`）；统一合并内核 `patch::merge_effective_inject`，打通 `Capabilities`、`loader.report().capabilities()`、`cordis inspect`、`cordis status` 与 `MethodAllowList` 权限桥接。
  2. **结构化错误模型平面**：将 `rust-cordis-abi` 拆为默认启用的 `ffi` feature 与零 `unsafe` 纯数据子集（`default-features = false`）；`rust-cordis-core` 仅依赖纯数据子集并直接重导出 `cordis_core::ErrorPayload`（与 `cordis_abi::ErrorPayload` 严格同一 `TypeId`）；新增 `classify_error_code` / `to_error_payload` 沿 `Error::source()` 链提取稳定错误码；`StreamSink` 在故障落地时即刻快照 `fault_code` 避免被消费者 `.take()` 抹除；T1 `TraceSink` 与 `#[cordis::service]`（三档 autoref 专化）端到端无损保留 `ErrorPayload`。
  3. **调用控制面与跨载体协作取消平面**：引入私有字段可扩展的 `CallOptions` 与 `CallContext`（惰性 Dekker `SeqCst` 栅栏 `CallCancelSlot`，热路径零锁零分配），直接替换 `ExternService::call` / `call_stream` 的 `caller_meta` 参数；提供 `Context::call_iface_with` / `call_iface_stream_with`（调前已取消短路 `host_cancel` + `not_executed`、安全 `CancellableCallFuture` Drop-to-Cancel、优雅卸载期保护）；T2 新增主动取消通知 `OP_CANCEL = 9` 与 `sdk::Ctx::on_cancel`，修复沉默流丢弃走 `drain_dispatch_tree` 级联取消全部子派发，并让 `ctx_call_iface` 返回 `dispatch_id` 支撑 `Ctx::call_iface_abortable` / `call_iface_detailed_abortable`。

---

## 1. 背景：Tier-2 服务编排暴露的三类结构性缺口

在纯叶子插件阶段（只提供服务、不编排其他服务），底座三处抽象短板尚未显露；首个多服务编排插件落地后，它们表现为三类同根问题而非单点缺陷：

1. **能力审阅与运行期依赖分裂**：原生插件无法在 `Plugin` trait 上静态声明可选依赖，只能依赖运行期在 `apply()` 中调用 `fiber.add_optional_inject(...)`。这导致预挂载能力清单（`Capabilities` / `inspect` / `loader.report` / `status`）与 `MethodAllowList` 对原生插件的可选消费面完全失明，而运行期可变 `inject` 又破坏了"预挂载声明即运行时真值"的不变量。
2. **结构化错误在内核与宏边界被压扁**：`rust-cordis-core` 刻意避免反向依赖 `rust-cordis-abi` 的 FFI 层，导致核心层与 T1 `TraceSink` 无法识别 ADR 0004 `ErrorPayload.code`，所有业务错误码退化成 `"iface_error"` / `"stream_failed"`；同时 `#[cordis::service]` 适配器对错误做 `Display` 字符串格式化，抹除了 `ErrorPayload` 与 `std::error::Error` 的类型与 `source()` 链。
3. **跨载体值调用缺乏正交控制面与协作取消**：`ExternService::call` 只携带 `Option<Config>`，值调用仅能丢弃 T1 Rust Future，无法把显式 `CancelToken` 或 Future Drop 跨 ABI 传播到 T2 挂起派发或外部子进程清理钩子；且 T2 沉默流（未推块、无 credit 等待）在消费者丢弃后仅释放流槽位，未级联清理后代派发或通知提供者。

---

## 2. 决定

### 2.1 平面一：声明式能力模型与 `inject` 挂载后封闭

- **统一声明入口**：
  - `Plugin::optional_inject(&self) -> Vec<String>`（默认空）、`with_optional_inject(Arc<dyn Plugin>, Vec<String>)`、`VolatilePlugin` / `Provided` 包装器全量透传；
  - `#[cordis::plugin(optional_inject(...))]` 编译期生成声明；
  - `Fiber::new` 建表阶段自动装载 `optional_inject`（与必需 `inject` 同名时必需优先），在 `internal/plugin` 观察者结束后调用 `Fiber::seal_inject()` 永久封闭 `inject` / `optional_inject`，之后调用 `add_inject` / `add_optional_inject` 一律硬拒绝返回 `Err`。
- **跨 ABI 零布局改动探测**：
  - 新增只读操作码 `OP_CAPABILITIES = 8`（`handle = 0` 调用，返回 `{"optionalInject": [...], "version": ...}`，纳入 `ffi_buf.rs` 只读扩容重试白名单）；旧 T2 插件返回 `STATUS_UNSUPPORTED` 时静默回退为空声明。
  - `PluginDesc` 布局保持 100% 冻结（与 `v1_shape.rs` / `abi_matrix.rs` 一致）。
- **单一合并真相与权限桥接**：
  - `cordis_host::patch::merge_effective_inject` 统一执行 `required = plugin_required ∪ row_required`、`optional = (plugin_optional ∪ row_optional) \ required`（升序去重），由 `loader.report().capabilities()`（新增 `"optionalInject"` 字段）、`cordis inspect`、`cordis status`（`CapabilityRow::inject_optional`）、`PluginManifest` / `PlanEntrySpec` / `PlanEntry`（`optionalRequires`）以及 `MethodAllowList::{allow_row_declared_injects, allow_row_capabilities, allow_plugin_declared_injects}` 共用。

### 2.2 平面二：零 `unsafe` 纯数据特征切分与单一 `TypeId` 结构化错误

- **分层 DAG 演进（不新增 crate）**：
  - `rust-cordis-abi` 引入 `default = ["ffi"]` feature，并在 `not(feature = "ffi")` 下声明 `#![cfg_attr(not(feature = "ffi"), forbid(unsafe_code))]`，仅编译纯数据 `error.rs`（`ErrorPayload`）。
  - `rust-cordis-core` 通过包别名 `cordis-abi-error = { package = "rust-cordis-abi", default-features = false }` 依赖该纯数据子集，继续保持 `#![forbid(unsafe_code)]`，并直接 `pub use cordis_abi_error::ErrorPayload;`——保证 `TypeId::of::<cordis_core::ErrorPayload>() == TypeId::of::<cordis_abi::ErrorPayload>()`。
  - `xtask/src/arch.rs` 强制守卫：`rust-cordis-core` 依赖 `rust-cordis-abi` 时必须满足 `uses_default_features == false` 且 `features.is_empty()`，严禁把 FFI / `unsafe` 引入核心层。
- **全链路错误码提取与保真**：
  - `cordis_core::classify_error_code` / `to_error_payload` 沿 `std::error::Error::source()` 链识别 `ErrorPayload`（忽略空/`"unknown"` 继续下探）、`StreamError`、`MethodUnauthorized`、`ResolveError`、`IfaceVersionMismatch`、`ValidationError`；
  - `cordis_host::ffi_buf::payload_of` 委托给 `cordis_core::to_error_payload`；
  - `StreamSink` 在 `fail_error` / `fail_after_drain` 写入故障时即刻持久化 `fault_code: Option<Box<str>>`，保证消费者先通过 `next().await` `.take()` 走错误对象后，T1 `TraceSink` 仍能记录精确 `ErrorPayload.code`；
  - `#[cordis::service]` 生成的 JSON 适配器采用三档 `&self` autoref 专化（调用端 `&&&ErrorAdapter::new(err)` 依次匹配 `ErrorPayload`/`cordis_core::Error`、`std::error::Error + Send + Sync + 'static`、以及普通 `Display`），零破坏保留 `String` 错误的同时无损穿透结构化错误。

### 2.3 平面三：正交调用控制面（`CallContext`）与跨载体协作取消（`OP_CANCEL`）

- **正交控制面（一步到位替换，不留双方法债）**：
  - 新增字段私有的 `CallOptions` 与 `CallContext`（含 `caller_meta`、`caller`、`correlation_id` 与惰性取消槽 `CallCancelSlot`），直接替换 `ExternService::call` / `ExternService::call_stream` 的 `caller_meta: Option<Config>` 参数。
  - `Context::call_iface_with` / `call_iface_stream_with` 在服务解析前即执行调前取消短路（返回 `ErrorPayload { code: "host_cancel", category: "cancel", certainty: "not_executed" }`），并由零 `unsafe` 的 `CancellableCallFuture`（及 `AsyncStream::attach_call_cancel`）在丢弃时自动触发 Drop-to-Cancel。
- **无锁热路径与弱内存序安全**：
  - `CallCancelSlot` 仅在提供者或载体实际调用 `cancel()` / `caller_cancel()` 时才物化组合 `CancelToken`，热路径零锁零分配；
  - `cancel_on_drop()` 与惰性初始化之间使用经典 Dekker `SeqCst` 栅栏配对，消除跨线程并发丢弃与物化之间的丢信号竞态。
- **卸载时序与取消语义边界**：
  - 调用方侧取消源严格为「显式 `CallOptions::with_cancel` ∪ Drop-to-Cancel」（T1 托管任务与 T2 派发树在卸载时通过显式取消或释放 Future 传播，避免在 T2 调用方设置 `instance.closed = true` 前抢跑回递出站错误）；
  - `CallContext::caller_cancel()` 仅包含调用方侧取消源，供 T2 `PluginIface` 区分「调用方主动取消（`host_cancel`）」与「提供方实例卸载排水（`host_lifecycle`）」；
  - 发起调用时若提供方已处于 `Unloading` 阶段（优雅卸载期收尾调用），不挂接已取消的提供方代次令牌，防止误杀正常清理调用。
- **跨 ABI `OP_CANCEL` 与 T2 可取消调用**：
  - 新增操作码 `OP_CANCEL = 9`（载荷含 `dispatch_id` 与结构化 `ErrorPayload` 字段），仅在实例存活期主动取消（`drain_dispatch_tree`）时在锁外、持 `ActiveCall` lease 投递；实例卸载清理（`run_teardown_ffi`）继续走既有 `OP_CLEANUP` / `OP_DISPOSE` 闭环，不重复发 `OP_CANCEL`；旧插件返回 `STATUS_UNSUPPORTED` 时静默降级。
  - `HostStreamObserver::finished(Abandoned)` 统一接入 `drain_dispatch_tree`，修复沉默流被丢弃后子派发泄漏与提供者无感知的问题。
  - `host_ctx_call_iface` 在 `call_iface_with` 之前登记出站 `DispatchTask` 并在内联响应中返回 `"dispatch_id"`，由 `cordis_abi::sdk::Ctx::{on_cancel, call_iface_abortable, call_iface_detailed_abortable}` 暴露给 T2 插件（并在 `fulfill` / `stream_close` / `stream_fail` / `stream_fail_payload` / `OP_CANCEL` / `OP_DISPOSE` / `OP_APPLY` 失败全路径自动回收取消闭包）。

---

## 3. 不承诺

- `OP_CANCEL` 与 `CallContext::cancel()` 均为**协作式取消信号**，不能强杀处于同步阻塞系统调用或死循环中的原生线程（见 `docs/support-contract.md` 非目标 #1 与 ADR 0005）。
- `Plugin::optional_inject()` 与 `OP_CAPABILITIES` 仍属插件自述声明，不是安全审批结论；`MethodAllowList::allow_row_declared_injects` / `allow_row_capabilities` 仅作为宿主显式选择调用的桥接辅助，默认仍保持 fail-closed 拒绝（非目标 #6）。

---

## 4. 验收与证据

- **架构与打包门禁**：`xtask/src/arch.rs::crate_dag_guard_rejects_core_enabling_abi_ffi_feature`、`real_repo_passes_all_arch_guards`、`cargo check -p rust-cordis-abi --no-default-features`、`xtask/src/package_check.rs`（打包顺序 `abi -> core`）。
- **平面一回归**：`crates/core/tests/three_planes_core.rs::plane1_declarative_optional_inject_and_volatile_forwarding`、`crates/core/tests/runtime_cycles.rs::post_mount_add_inject_and_optional_inject_are_hard_rejected`、`crates/sdk/tests/three_planes_sdk.rs::plugin_macro_emits_optional_inject_and_version_and_activates_without_optional`、`crates/host/tests/three_planes_capabilities.rs::{plane1_t2_op_capabilities_and_allow_list_bridge, plane1_loader_report_and_method_allow_list_bridge_optional_inject}`、`crates/cli/tests/optional_inject_parity.rs::inspect_and_status_report_identical_plugin_declared_optional_inject`。
- **平面二回归**：`crates/host/tests/three_planes_capabilities.rs::plane2_core_and_abi_error_payload_share_identical_type_id`、`crates/core/tests/three_planes_core.rs::plane2_t1_trace_preserves_error_payload_codes_across_value_and_stream`、`crates/sdk/tests/three_planes_sdk.rs::service_macro_preserves_error_payload_std_error_boxed_error_and_display`。
- **平面三回归**：`crates/core/tests/three_planes_core.rs::plane3_t1_call_context_cancel_drop_and_graceful_teardown`、`crates/host/tests/three_planes_op_cancel.rs::{plane3_t2_op_cancel_value_silent_stream_and_child_cascade, plane3_legacy_t2_plugin_unsupported_op_cancel_degrades_silently}`、`crates/host/tests/three_planes_t2_abortable.rs::plane3_t2_call_iface_abortable_cancels_t1_provider_and_preserves_error_payload`。
