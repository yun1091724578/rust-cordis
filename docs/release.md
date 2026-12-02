# 发布清单与门禁

## 可发布 crate 与发布顺序

按依赖顺序发布到 crates.io（`cordis-components`、`cordis-cli` 与 `examples/*` 保持 `publish = false`）：

1. `rust-cordis-abi`
2. `rust-cordis-core`
3. `rust-cordis-macros`
4. `rust-cordis-host`
5. `rust-cordis-sdk`（库名 `cordis`）

## 当前版本

- **`0.1.9`**（tag `v0.1.9`，详见 [ADR 0013](adr/0013-declarative-capabilities-unified-errors-and-call-cancellation.md)）：三平面底座升级（声明式可选依赖与挂载后硬封闭、统一单一 `TypeId` 结构化错误、正交调用控制面与跨载体协作取消；`PluginDesc` / `HostApi` 二进制布局保持 100% 冻结）：
  - **平面一（声明式能力模型）**：新增 `Plugin::optional_inject()`、`with_optional_inject`、`#[cordis::plugin(optional_inject(...))]` 与 T2 只读元数据操作码 `OP_CAPABILITIES = 8`（`handle = 0` 预挂载探测 `optionalInject` 与 `version`，旧插件 `STATUS_UNSUPPORTED` 自动回退）；挂载建表后永久封闭 `Fiber::add_inject` / `add_optional_inject`；统一 `patch::merge_effective_inject` 打通 `Capabilities`、`loader.report().capabilities().optionalInject`、`cordis inspect` / `status`、`PluginManifest` / `PlanEntry`（`optionalRequires`）与 `MethodAllowList::{allow_row_declared_injects, allow_row_capabilities, allow_plugin_declared_injects}`。
  - **平面二（统一结构化错误与 T1 Trace 精准归因）**：`rust-cordis-abi` 拆分默认 `ffi` feature 与零 `unsafe` 纯数据子集（`default-features = false`），`rust-cordis-core` 仅依赖纯数据子集并重导出 `cordis_core::ErrorPayload`（与 `cordis_abi::ErrorPayload` 严格同一 `TypeId`，受 `xtask arch` 守卫）；新增 `classify_error_code` / `to_error_payload` 沿 `Error::source()` 链提取错误码，`StreamSink` 故障快照 `fault_code`，T1 `TraceSink` 完整保留 `ErrorPayload.code`，`#[cordis::service]` 三档 autoref 专化无损透传 `ErrorPayload` / `std::error::Error` / `cordis_core::Error` 并零破坏兼容 `Display`。
  - **平面三（正交调用控制面与跨载体协作取消）**：新增 `CallOptions` 与 `CallContext`（惰性无锁 Dekker `SeqCst` 栅栏 `CallCancelSlot`），将 `ExternService::{call, call_stream}` 升级为接收 `CallContext`，新增 `Context::{call_iface_with, call_iface_stream_with}`（调前短路 `host_cancel` + `not_executed`、安全 `CancellableCallFuture` Drop-to-Cancel、优雅卸载期保护）；T2 新增 `OP_CANCEL = 9` 与 `sdk::Ctx::on_cancel`，修复沉默流丢弃经 `drain_dispatch_tree` 级联清理子派发，并让 `ctx_call_iface` 返回 `dispatch_id` 支撑 `sdk::Ctx::{call_iface_abortable, call_iface_detailed_abortable}`。
- **`0.1.8`**（tag `v0.1.8`）：代次取消原语、结构化流错误、T1 原生服务流/追踪扩展与 SDK `macros` 可选裁剪（无破坏性变更）：
  - **代次取消与显式 Effect 句柄**：新增 `Fiber::generation_cancel_token`、`Context::generation_cancel_token`（每代 `apply()` 绑定独立取消令牌，无需额外注册 `effect` 回调即可在重载/卸载时自动取消），新增 `CancelToken::already_cancelled` / `CancelToken::child` / `CancelToken::link_all`（多源取消联动并自动回收死链接）及 `EffectHandle` / `Fiber::try_effect_handle`。
  - **结构化流错误与 T1 服务流/追踪钩子**：新增 `StreamErrorKind` / `StreamError` 与 `StreamSink::fail_after_drain`（排空已入队缓冲后再交付终态错误）；`ExternService` 新增带默认实现的 `stream_window`、`is_async_stream`（先校验托管条件再首次 poll，避免无宿主运行时先触发外部副作用）与 `trace_native_calls`（结合 `Store::resolve_with_owner` 为关键 T1 原生服务开启逐跳 `TraceRecord` 归因）；`host::ffi_buf::payload_of` 保留 `StreamError` 的 `code` / `category` / `certainty`。
  - **SDK 门面按需裁剪与 API 清单同步**：`rust-cordis-sdk` 新增可选 `macros` 特性（保持默认开启向后兼容），支持 `default-features = false` 的纯 Rust 消费者免拉取过程宏依赖；同步更新 `xtask inventory` 与 `docs/api-inventory.md`。
- **`0.1.7`**（tag `v0.1.7`）：正确性加固、并发收敛修复、零行为变更重构与三平台/Miri/1M-soak 验证闭环（无新增破坏性变更）：
  - **ABI 边界与内存安全（Miri 全量零 UB / 零告警）**：`HostApi::field_at` 改用 `checked_add` 防算术溢出；`Out::write` 显式校验非零 `cap` 下的空指针与 `isize::MAX` 上限；`sdk::attach` 改按字节拷贝读取前 8 字节 `(abi_version, size)` 消除未对齐解引用 UB；`DescSlot` 改用 `SyncDescPtr(*const PluginDesc)` 保持 strict provenance。
  - **核心生命周期与并发收敛**：`Fiber::unload()` 入口通过 `is_disposed_quiescent()` 成为真正幂等操作，彻底消除滞后 `settle()` 将终态 `Disposed` 反弹回 `Unloading` 的竞态；`Fiber::set_state` 固化 `Disposed` 吸收态约束；`Store::on_commit_async` 支持在 `update_with` 内异步落盘，避免阻塞 Tokio worker；修复 `CancelToken` 多等待者唤醒、`Store` 运行时锁序与 `Context::once` 手动释放清理、`App::close` 重入保活。
  - **宿主与工具链加固**：per-App 策略（方法白名单、启动策略、派发策略）下沉至 `Store` 扩展槽位，消除全局裸指针表；加固 `ffi_buf`、`staging`、`plan`、`js` 与 `patch` 边界；拆分 `crates/host/src/ffi_exports.rs` 与 `crates/host/src/loader/` 子模块；`nightly-soak` 接入 `rust-cordis-abi` Miri 门禁并跑通 1,000,000 cycles soak + dhat + Miri；`docs/platform-matrix.md` 更新为三平台实测通过基线。
- **`0.1.6`**（tag `v0.1.6`）：
  - **结构化流错误与受管后台任务**：新增 `StreamSink::fail_error`、`HostApi::ctx_stream_fail_payload`（尾追加独立协商的结构化流错误入口，保留原 `ctx_stream_fail` 纯文本语义并对 `0.1.5` 及更早宿主自动降级）与 `abi::sdk::Ctx::stream_fail_payload`；新增 `Ctx::spawn_scoped` / `Fiber::spawn_scoped` / `SpawnScopedError` / `ReloadDeferred`（归属 fiber 生命周期的受管后台任务，自动取消等待、首次 poll 前后释放保序、防重入自锁与 ADR 0011 `correlation_id` 透传）。
    - **`ReloadDeferred` 调用方处理**：受管后台任务（`spawn_scoped` / 原生流任务）内部重入调用所属、祖先或提供者 fiber 的 `Fiber::restart` / `Fiber::update` / `Fiber::update_with` 触发重载时，为避免与 `dispose_native_tasks` 自锁且不误报尚未执行的新一代 `apply()` 成功，调用会返回 `Err`（`err.downcast_ref::<ReloadDeferred>()` 可精确匹配），而不返回 `Ok(())` 或 `UpdateOutcome::Restarted`。调用方应据此区分“重载已受理推迟”与“重载失败”：检查 `deferred.is_scheduled()`（为 `true` 表示收敛已移交后台任务，当前任务应尽快退出以放行卸载；为 `false` 表示当前无活跃 Tokio 运行时，需在外部显式调用 `fiber.settle().await`），并在受管任务外部通过 `fiber.settle().await` / `fiber.state()` / `fiber.error()` 观测新一代的最终收敛结果。
  - **可观测关停、结构化热重载报告与三段等待预算**：
    - `core` 新增 `CloseReport`、`CloseStatus`（`Completed` / `CompletedWithErrors` / `TimedOut` / `Deferred`）、`CleanupError`、`CleanupErrorKind`、`LifecyclePolicy`（按 `apply_timeout_ms` / `drain_timeout_ms` / `dispose_timeout_ms` 拆分预算，缺省全 `None` 且拒绝 `Some(0)`）、`BackgroundCleanupGuard`，以及 `App::set_lifecycle_policy` / `App::close_with_report`、`Fiber::dispose_with_report` / `cleanup_errors` / `record_cleanup_error` / `defer_background_cleanup` / `pending_background_cleanups` / `wait_background_cleanups` / `should_offload_dispose`、`Store::pending_background_cleanups` / `wait_background_cleanups`。
    - `host` 统一 T2 动态库与暂存副本联合保活（`LoadedLibrary`，ADR 0005 §4），支持 `OP_APPLY` / `OP_CLEANUP` / `OP_DISPOSE` 预算移交与后台排空；新增 `ReloadReport`、`ReloadStatus`（显式区分 `Active` 与 `Pending`）、`reload_one_report`、`reload_one_with_plugin`、`LoaderState::last_reload` 与 `loader.report["lastReload"]`；对账卸载/替换、失败挂载与热重载回滚统一遵守 `dispose_timeout_ms` 并在旧/失败实例后台清理归零前阻断旁路重挂与并发更新。
    - **后台清理未归零时的重载语义**：`restart` / `update` / 依赖驱动的重新激活若遇到上一代超出预算、已移交后台的清理尚未完成，fiber 停在 `Pending`（不记 `error`），返回 `Err(ReloadDeferred)` 且 `is_waiting_for_cleanup() == true`，并在 `Fiber::wait_background_cleanups()` 归零后**自动重试**装载新一代；超时本身记为 `CleanupErrorKind::Timeout`。只有新一代 `apply()` 真实失败才进入 `Failed`（仍需 `update()` 恢复）。
  - **上游失败关联、行级启动策略与宿主绑定方法白名单**：
    - `core` 新增 `CallerIdentity`、`MethodUnauthorized`、`CallAuthHook`、`Context::caller_identity`、`Fiber::host_label`、`Store::set_call_auth_hook` / `has_call_auth_hook` / `authorize_call` / `plugin_with_host_label`。
    - `host` 新增 `RowStartup`（YAML `startup` / `required` / `optional`，含组行继承与回写保真）、`FailureCategory`（`RuntimeUnavailable` / `Source` / `Integrity` / `PersistedState`）、`FailureDisposition`（`Fail` / `Degrade`）、`StartupPolicy`、`MethodAllowList`（per-App 默认拒绝，覆盖宿主受管 `call_iface` / `call_iface_stream` / T2 `ctx_call_iface`，按宿主绑定身份校验且不覆盖原生类型直调与事件派发）、`LoadFailure`、`FailedRow`、`PendingUpstreamFailure`、`CorrelatedPendingInject`、`CorrelatedPendingRow`、`LoaderState::failed_rows` / `degraded_rows` / `persisted_state_errors` / `correlated_pending_report`、`PluginSource::load_classified` / `plan_entry_classified`（与 `strict_sidecars = true` 依赖预检对齐）。
    - `cordis-cli`（`publish = false`）同步接入上述策略参数与诊断输出（`RunOptions` / `RunReport::close_report` / `StatusReport` 及 CLI 参数 `--strict-sidecars`、`--degrade-source`、`--degrade-integrity`、`--degrade-persisted-state`、`--apply-timeout-ms`、`--drain-timeout-ms`、`--dispose-timeout-ms`）。
- **`0.1.5`**（tag `v0.1.5`）：为公开 `cordis_abi::ErrorPayload` 实现 `Display + Error`，宿主 `payload_of` 优先保留其结构化 `code` / `category` / `certainty` / `retry` / `detail`。
- **`0.1.4`**（tag `v0.1.4`）：`Ctx::call_iface_stream` 透传 `correlation_id`。
- **`0.1.3`**（tag `v0.1.3`）：首次发布门面 crate `rust-cordis-sdk`，引入 ADR 0011 跨 ABI `correlation_id` 传播。

## 发布前门禁

- `cargo xtask ci`：格式检查、契约/API 清单/平台矩阵检查、`clippy -D warnings --all-features`、全量测试、doctest、demo 快照与真 DLL 消费者测试。
- `cargo xtask package-check`：在隔离目录用打包产物构建消费者并跑一次跨 ABI 服务调用（验证无本地 `path` 后门）。
- 产物封存与历史版本回归格式见 [`docs/release-seal.md`](release-seal.md)；平台快照见 [`docs/platform-matrix.md`](platform-matrix.md)；夜间 soak 见 [`.github/workflows/nightly-soak.yml`](../.github/workflows/nightly-soak.yml)。
- 许可证：`MIT OR Apache-2.0`（根目录 `LICENSE-MIT` / `LICENSE-APACHE`）。
